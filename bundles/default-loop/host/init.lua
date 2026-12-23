-- The built-in Freya default-loop plugin.
--
-- The package contributes one service, `freya.default_loop`, whose closed
-- operation table is implemented in `host/lib/loop.lua`. All agent-loop,
-- prompt-assembly, hook and approval policy lives in this Lua package; the
-- runtime only provides generic host capabilities. Service operations return
-- a structured table with `ok = true` or `ok = false, error = { code, message }`
-- so invalid requests fail structurally without raising Lua errors.

local loop = require("host.lib.loop")

local MAX_LOOPS = 16
local next_loop = 0
local records = {}

local function failure(code, message)
    return {
        ok = false,
        error = {
            code = code,
            message = message,
        },
    }
end

local function normalize_error(value, fallback_code)
    local text = tostring(value)
    local code = loop.extract_code(text)
    return {
        code = code or fallback_code,
        message = loop.truncate_utf8(text, 1024),
    }
end

local function terminal_state(record)
    return record.state ~= "running"
end

local function evictable_loop_id()
    local oldest = nil
    for loop_id, record in pairs(records) do
        if terminal_state(record) then
            if oldest == nil or record.sequence < records[oldest].sequence then
                oldest = loop_id
            end
        end
    end
    return oldest
end

local function record_count()
    local count = 0
    for _ in pairs(records) do
        count = count + 1
    end
    return count
end

local function start_loop(request)
    if record_count() >= MAX_LOOPS then
        local evict = evictable_loop_id()
        if evict ~= nil then
            records[evict] = nil
        else
            return failure("LOOP_CAPACITY", "the plugin already holds the maximum active loops")
        end
    end
    next_loop = next_loop + 1
    local loop_id = "freya.default_loop." .. tostring(next_loop)
    local record = {
        loop_id = loop_id,
        sequence = next_loop,
        state = "running",
        task = nil,
        result = nil,
        error = nil,
    }
    records[loop_id] = record
    local spawn_ok, spawned = pcall(function()
        return freya.async.spawn(function()
            local ok, value = pcall(loop.run, request)
            if ok then
                if type(value) == "table" and value.stop_reason == "cancelled" then
                    record.state = "cancelled"
                    record.error = value.error or {
                        code = "LOOP_CANCELLED",
                        message = "the default loop was cancelled",
                    }
                else
                    record.state = "completed"
                    record.result = value
                end
            else
                local normalized = normalize_error(value, "LOOP_FAILED")
                if normalized.code == "CANCELLED" or normalized.code == "LOOP_CANCELLED" then
                    record.state = "cancelled"
                    normalized.code = "LOOP_CANCELLED"
                else
                    record.state = "failed"
                end
                record.error = normalized
            end
        end)
    end)
    if not spawn_ok then
        records[loop_id] = nil
        local normalized = normalize_error(spawned, "LOOP_FAILED")
        return failure(normalized.code, normalized.message)
    end
    record.task = spawned
    return {
        ok = true,
        loop_id = loop_id,
        state = "running",
    }
end

local function status_entry(loop_id, record, found)
    local reply = {
        ok = true,
        found = found,
        loop_id = loop_id,
        state = record.state,
    }
    if record.result ~= nil then
        reply.result = record.result
    end
    if record.error ~= nil then
        reply.error = record.error
    end
    return reply
end

local function handle_status(arguments)
    local loop_id = arguments.loop_id
    if type(loop_id) ~= "string" or #loop_id == 0 or #loop_id > 128 then
        return failure("LOOP_INVALID_REQUEST", "status requires a bounded loop_id string")
    end
    local record = records[loop_id]
    if record == nil then
        return {
            ok = true,
            found = false,
            loop_id = loop_id,
            state = "unknown",
        }
    end
    return status_entry(loop_id, record, true)
end

local function handle_take(arguments)
    local loop_id = arguments.loop_id
    if type(loop_id) ~= "string" or #loop_id == 0 or #loop_id > 128 then
        return failure("LOOP_INVALID_REQUEST", "take requires a bounded loop_id string")
    end
    local record = records[loop_id]
    if record == nil then
        return {
            ok = true,
            found = false,
            loop_id = loop_id,
            state = "unknown",
        }
    end
    local reply = status_entry(loop_id, record, true)
    if terminal_state(record) then
        records[loop_id] = nil
    end
    return reply
end

local function handle_cancel(arguments)
    local loop_id = arguments.loop_id
    if type(loop_id) ~= "string" or #loop_id == 0 or #loop_id > 128 then
        return failure("LOOP_INVALID_REQUEST", "cancel requires a bounded loop_id string")
    end
    local record = records[loop_id]
    if record == nil then
        return {
            ok = true,
            found = false,
            cancelled = false,
            loop_id = loop_id,
            state = "unknown",
        }
    end
    local cancelled = false
    if record.state == "running" and record.task ~= nil then
        cancelled = record.task.cancel(record.task)
    end
    return {
        ok = true,
        found = true,
        cancelled = cancelled,
        loop_id = loop_id,
        state = record.state,
    }
end

local function handle_run(arguments)
    local request = arguments.request
    local parsed, error = loop.validate_request(request, false)
    if parsed == nil then
        return { ok = false, error = error }
    end
    local ok, result = pcall(loop.run, parsed)
    if not ok then
        return { ok = false, error = normalize_error(result, "LOOP_FAILED") }
    end
    return {
        ok = true,
        result = result,
    }
end

local function handle_start(arguments)
    local request = arguments.request
    local parsed, error = loop.validate_request(request, true)
    if parsed == nil then
        return { ok = false, error = error }
    end
    return start_loop(parsed)
end

freya.context.register_service("freya.default_loop", function(arguments)
    if type(arguments) ~= "table" then
        return failure("LOOP_INVALID_REQUEST", "the default loop service expects an operation table")
    end
    if arguments.op == "run" then
        return handle_run(arguments)
    elseif arguments.op == "start" then
        return handle_start(arguments)
    elseif arguments.op == "status" then
        return handle_status(arguments)
    elseif arguments.op == "take" then
        return handle_take(arguments)
    elseif arguments.op == "cancel" then
        return handle_cancel(arguments)
    end
    return failure("LOOP_INVALID_REQUEST", "unknown default loop operation")
end)
