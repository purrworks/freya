-- Bounded subagent orchestration over the default loop and generic jobs.
--
-- The plugin keeps an in-memory, per-activation table of at most 16 tracked
-- subagent records. Each accepted subagent submits exactly one generic
-- `job/v1` background job whose one-shot callback invokes the injected
-- `freya.default_loop` service with the validated loop request and returns a
-- bounded loop result (or raises a structured `SUBAGENT_*` marker that the host
-- job primitive records as its bounded failure). All records reconcile from
-- authoritative `freya.jobs.status` records on every operation, so a cancelled
-- or late job can never report a false result. Unload, reload, stop and runtime
-- drop cancel jobs and discard records through the generic job and lifecycle
-- primitives; this module holds no external state.

local spec = require("host.lib.spec")

local M = {}

local SERVICE_NAME = "freya.subagent"
local DEFAULT_LOOP_SERVICE = "freya.default_loop"

local state = {
    records = {},
    next_sequence = 1,
}

local function failure(code, message)
    return {
        ok = false,
        error = {
            code = spec.truncate_utf8(tostring(code), spec.MAX_CODE_BYTES),
            message = spec.truncate_utf8(tostring(message), spec.MAX_ERROR_MESSAGE_BYTES),
        },
    }
end

local function has_only_fields(value, allowed)
    for key in pairs(value) do
        if type(key) ~= "string" or allowed[key] ~= true then
            return false
        end
    end
    return true
end

local function reset_state()
    state.records = {}
    state.next_sequence = 1
end

local function sorted_entries()
    local entries = {}
    for _, entry in pairs(state.records) do
        entries[#entries + 1] = entry
    end
    table.sort(entries, function(left, right)
        return left.sequence < right.sequence
    end)
    return entries
end

local function active_finished_counts()
    local active = 0
    local finished = 0
    for _, entry in pairs(state.records) do
        if spec.ACTIVE_STATES[entry.state] then
            active = active + 1
        elseif spec.TERMINAL_STATES[entry.state] then
            finished = finished + 1
        end
    end
    return active, finished
end

local function host_error(value, fallback_code)
    local text = tostring(value)
    return spec.extract_code(text) or fallback_code,
        spec.truncate_utf8(text, spec.MAX_ERROR_MESSAGE_BYTES)
end

-- One generic job callback shared by every subagent job. It calls the injected
-- default-loop `run` operation with the validated loop request and maps the
-- bounded loop outcome into the job result or a structured failure marker.
-- Unexpected service or shape failures fail only this job.
local function run_loop_job(work)
    local ok_call, reply = pcall(function()
        return freya.services.call(DEFAULT_LOOP_SERVICE, {
            op = "run",
            request = work,
        })
    end)
    if not ok_call then
        local code, message = host_error(reply, "SERVICE_FAILED")
        if code == "CANCELLED" or code == "LOOP_CANCELLED" then
            error("[SUBAGENT_CANCELLED] " .. spec.truncate_utf8(message, 400))
        end
        error("[SUBAGENT_EXECUTION_FAILED] " .. spec.truncate_utf8(message, 400))
    end
    if type(reply) ~= "table" then
        error("[SUBAGENT_INVALID_RESULT] the default loop returned a malformed service reply")
    end
    if reply.ok ~= true then
        local code = "LOOP_INVALID_REQUEST"
        local message = "the default loop rejected the subagent request"
        if type(reply.error) == "table" then
            if type(reply.error.code) == "string" then
                code = reply.error.code
            end
            if type(reply.error.message) == "string" then
                message = reply.error.message
            end
        end
        error(
            "[SUBAGENT_LOOP_REJECTED] "
                .. spec.truncate_utf8(code .. ": " .. message, 400)
        )
    end
    local result = reply.result
    if type(result) ~= "table" then
        error("[SUBAGENT_INVALID_RESULT] the default loop returned a malformed result")
    end
    if result.ok == true then
        if result.stop_reason ~= "completed" then
            error("[SUBAGENT_INVALID_RESULT] the default loop returned an unexpected stop reason")
        end
        local bounded, result_error = spec.bound_loop_result(result)
        if bounded == nil then
            error(
                "["
                    .. result_error.code
                    .. "] "
                    .. spec.truncate_utf8(result_error.message, 400)
            )
        end
        return bounded
    end
    local code = "LOOP_FAILED"
    local message = "the default loop did not complete"
    if type(result.error) == "table" then
        if type(result.error.code) == "string" then
            code = result.error.code
        end
        if type(result.error.message) == "string" then
            message = result.error.message
        end
    end
    local normalized = spec.truncate_utf8(code, 64) .. ": " .. spec.truncate_utf8(message, 320)
    if result.stop_reason == "cancelled" then
        error("[SUBAGENT_CANCELLED] " .. normalized)
    end
    error("[SUBAGENT_LOOP_FAILED] " .. normalized)
end

-- Submits one generic host job for a validated loop request. Returns the
-- bounded receipt or `nil, code, message` without mutating plugin state.
local function submit_host_job(label, request)
    local ok, receipt = pcall(function()
        return freya.jobs.submit({
            label = label,
            input = request,
            run = run_loop_job,
        })
    end)
    if not ok then
        local code, message = host_error(receipt, "SUBAGENT_JOB_REJECTED")
        return nil, code, message
    end
    if type(receipt) ~= "table" or type(receipt.job_id) ~= "string" then
        return nil, "SUBAGENT_JOB_REJECTED", "the host job primitive returned a malformed receipt"
    end
    local valid = spec.validate_id(receipt.job_id)
    if not valid then
        return nil, "SUBAGENT_JOB_REJECTED", "the host job primitive returned a malformed job identity"
    end
    if receipt.state ~= nil and receipt.state ~= "queued" then
        return nil, "SUBAGENT_JOB_REJECTED", "the host job receipt is not in the queued state"
    end
    return receipt
end

local function map_job_record(entry, record)
    local job_state = record.state
    if type(job_state) ~= "string" then
        return nil, {
            code = "SUBAGENT_INVALID_RESULT",
            message = "the host job record state is malformed",
        }
    end
    if spec.ACTIVE_STATES[job_state] then
        entry.state = job_state
        entry.result = nil
        entry.error = nil
        entry.job_error = nil
        return true
    end
    if job_state == "succeeded" then
        local bounded, result_error = spec.bound_loop_result(record.value)
        if bounded == nil then
            entry.state = "failed"
            entry.result = nil
            entry.error = result_error
            entry.job_error = nil
            return true
        end
        entry.state = "succeeded"
        entry.result = bounded
        entry.error = nil
        entry.job_error = nil
        return true
    end
    if job_state == "failed" then
        local raw_code = "CALLBACK_FAILED"
        local raw_message = "the subagent job failed without a diagnostic"
        local raw = record.error
        if type(raw) == "table" then
            if type(raw.code) == "string" and #raw.code > 0 then
                raw_code = raw.code
            end
            if type(raw.message) == "string" and #raw.message > 0 then
                raw_message = raw.message
            end
        end
        local normalized, job_error = spec.normalize_job_failure(raw_code, raw_message)
        entry.state = "failed"
        entry.result = nil
        entry.error = normalized
        entry.job_error = job_error
        return true
    end
    if job_state == "cancelled" then
        entry.state = "cancelled"
        entry.result = nil
        entry.error = nil
        entry.job_error = nil
        return true
    end
    return nil, {
        code = "SUBAGENT_INVALID_RESULT",
        message = "the host job record state is not recognized",
    }
end

-- Reconciles one tracked entry from the authoritative host job record.
-- Returns `"ok"`, `"missing"` when the host no longer retains the job, or
-- `nil, error_table` for an unexpected host or shape failure.
local function reconcile_entry(entry)
    local ok, record = pcall(function()
        return freya.jobs.status(entry.job_id)
    end)
    if not ok then
        local code, message = host_error(record, "SUBAGENT_JOB_REJECTED")
        if code == "JOB_NOT_FOUND" or code == "JOB_REJECTED" then
            return "missing"
        end
        return nil, { code = code, message = message }
    end
    if type(record) ~= "table" then
        return nil, {
            code = "SUBAGENT_INVALID_RESULT",
            message = "the host job record is malformed",
        }
    end
    local mapped, record_error = map_job_record(entry, record)
    if not mapped then
        return nil, record_error
    end
    return "ok"
end

local function find_entry(subagent_id)
    return state.records[subagent_id]
end

local function lookup_entry(arguments)
    if not has_only_fields(arguments, { op = true, subagent_id = true }) then
        return nil, failure(
            "SUBAGENT_INVALID_REQUEST",
            "the operation contains an unknown field; allowed fields are op and subagent_id"
        )
    end
    if arguments.subagent_id == nil then
        return nil, failure("SUBAGENT_INVALID_REQUEST", "the operation requires a subagent_id")
    end
    local valid, id_error = spec.validate_id(arguments.subagent_id)
    if not valid then
        return nil, failure(id_error.code, id_error.message)
    end
    local entry = find_entry(arguments.subagent_id)
    if entry == nil then
        return nil, failure(
            "SUBAGENT_UNKNOWN",
            "the subagent is not tracked by this plugin activation"
        )
    end
    local outcome, reconcile_error = reconcile_entry(entry)
    if outcome == "missing" then
        state.records[entry.subagent_id] = nil
        return nil, failure(
            "SUBAGENT_UNKNOWN",
            "the subagent is no longer retained by the host job table"
        )
    end
    if outcome == nil then
        return nil, failure(reconcile_error.code, reconcile_error.message)
    end
    return entry
end

local function plan_slots(required)
    local entries = sorted_entries()
    local free = spec.MAX_TRACKED - #entries
    if free >= required then
        return { evict = {}, missing = {} }
    end
    local need = required - free
    local evict = {}
    local missing = {}
    for _, entry in ipairs(entries) do
        if #evict + #missing >= need then
            break
        end
        local outcome, reconcile_error = reconcile_entry(entry)
        if outcome == "missing" then
            missing[#missing + 1] = entry.subagent_id
        elseif outcome == nil then
            return nil, reconcile_error
        elseif spec.TERMINAL_STATES[entry.state] then
            evict[#evict + 1] = entry.subagent_id
        end
    end
    if #evict + #missing < need then
        return nil, {
            code = "SUBAGENT_HISTORY_FULL",
            message = "the subagent tracker already holds the maximum of "
                .. tostring(spec.MAX_TRACKED)
                .. " active records",
        }
    end
    return { evict = evict, missing = missing }
end

local function apply_removals(plan)
    for _, subagent_id in ipairs(plan.missing) do
        state.records[subagent_id] = nil
    end
    for _, subagent_id in ipairs(plan.evict) do
        state.records[subagent_id] = nil
    end
end

local function insert_record(receipt, info)
    local job_id = receipt.job_id
    local sequence = state.next_sequence
    state.next_sequence = sequence + 1
    local entry = {
        sequence = sequence,
        subagent_id = job_id,
        job_id = job_id,
        label = info.label,
        input_preview = info.input_preview,
        model = info.model,
        state = "queued",
        result = nil,
        error = nil,
        job_error = nil,
    }
    state.records[job_id] = entry
    return entry
end

local function status_reply(entry)
    local reply = {
        ok = true,
        found = true,
        subagent_id = entry.subagent_id,
        job_id = entry.job_id,
        label = entry.label,
        state = entry.state,
    }
    if entry.result ~= nil then
        reply.result = entry.result
    end
    if entry.error ~= nil then
        reply.error = entry.error
    end
    if entry.job_error ~= nil then
        reply.job_error = entry.job_error
    end
    return reply
end

local function handle_submit(arguments)
    if not has_only_fields(arguments, { op = true, spec = true }) then
        return failure(
            "SUBAGENT_INVALID_REQUEST",
            "submit contains an unknown field; allowed fields are op and spec"
        )
    end
    if arguments.spec == nil then
        return failure("SUBAGENT_INVALID_REQUEST", "submit requires a spec table")
    end
    local request, info = spec.validate_spec(arguments.spec)
    if request == nil then
        return failure(info.code, info.message)
    end
    local plan, plan_error = plan_slots(1)
    if plan == nil then
        return failure(plan_error.code, plan_error.message)
    end
    local receipt, code, message = submit_host_job(info.label, request)
    if receipt == nil then
        return failure(code, message)
    end
    apply_removals(plan)
    insert_record(receipt, info)
    return {
        ok = true,
        subagent_id = receipt.job_id,
        job_id = receipt.job_id,
        state = "queued",
        label = info.label,
    }
end

local function fan_out_specs(value)
    if type(value) ~= "table" then
        return nil, failure("SUBAGENT_INVALID_REQUEST", "fan_out.specs must be an array of specs")
    end
    local count = 0
    local maximum = 0
    for key in pairs(value) do
        if type(key) ~= "number" or key < 1 or key ~= math.floor(key) then
            return nil, failure("SUBAGENT_INVALID_REQUEST", "fan_out.specs must be a sequential array")
        end
        count = count + 1
        if key > maximum then
            maximum = key
        end
    end
    if maximum ~= count then
        return nil, failure("SUBAGENT_INVALID_REQUEST", "fan_out.specs must be a sequential array")
    end
    if count == 0 or count > spec.MAX_FAN_OUT then
        return nil, failure(
            "SUBAGENT_INVALID_REQUEST",
            "fan_out.specs must contain between 1 and "
                .. tostring(spec.MAX_FAN_OUT)
                .. " specs"
        )
    end
    local validated = {}
    for index = 1, count do
        local request, info = spec.validate_spec(value[index])
        if request == nil then
            return nil, failure(
                info.code,
                "fan_out.specs[" .. tostring(index) .. "]: " .. info.message
            )
        end
        validated[index] = {
            request = request,
            info = info,
        }
    end
    return validated
end

local function handle_fan_out(arguments)
    if not has_only_fields(arguments, { op = true, specs = true }) then
        return failure(
            "SUBAGENT_INVALID_REQUEST",
            "fan_out contains an unknown field; allowed fields are op and specs"
        )
    end
    if arguments.specs == nil then
        return failure("SUBAGENT_INVALID_REQUEST", "fan_out requires a specs array")
    end
    local validated, validation_error = fan_out_specs(arguments.specs)
    if validated == nil then
        return validation_error
    end
    local plan, plan_error = plan_slots(#validated)
    if plan == nil then
        return failure(plan_error.code, plan_error.message)
    end
    local receipts = {}
    for index, item in ipairs(validated) do
        local receipt, code, message = submit_host_job(item.info.label, item.request)
        if receipt == nil then
            for _, submitted in ipairs(receipts) do
                pcall(function()
                    return freya.jobs.cancel(submitted.receipt.job_id)
                end)
            end
            return failure(
                code,
                "fan_out.specs[" .. tostring(index) .. "]: " .. tostring(message)
            )
        end
        receipts[index] = {
            receipt = receipt,
            info = item.info,
        }
    end
    apply_removals(plan)
    local subagents = {}
    for index, item in ipairs(receipts) do
        local entry = insert_record(item.receipt, item.info)
        subagents[index] = {
            subagent_id = entry.subagent_id,
            job_id = entry.job_id,
            state = "queued",
            label = entry.label,
        }
    end
    return {
        ok = true,
        count = #subagents,
        subagents = subagents,
    }
end

local function handle_status(arguments)
    local entry, reply = lookup_entry(arguments)
    if entry == nil then
        return reply
    end
    return status_reply(entry)
end

local function handle_result(arguments)
    local entry, reply = lookup_entry(arguments)
    if entry == nil then
        return reply
    end
    if spec.ACTIVE_STATES[entry.state] then
        return failure(
            "SUBAGENT_NOT_FINISHED",
            "the subagent job is still " .. tostring(entry.state)
        )
    end
    if entry.state == "succeeded" then
        return status_reply(entry)
    end
    if entry.state == "failed" then
        return {
            ok = false,
            found = true,
            subagent_id = entry.subagent_id,
            job_id = entry.job_id,
            label = entry.label,
            state = "failed",
            error = entry.error,
            job_error = entry.job_error,
        }
    end
    return {
        ok = false,
        found = true,
        subagent_id = entry.subagent_id,
        job_id = entry.job_id,
        label = entry.label,
        state = "cancelled",
        error = {
            code = "SUBAGENT_CANCELLED",
            message = "the subagent job was cancelled before it produced a result",
        },
    }
end

local function handle_list(arguments)
    if not has_only_fields(arguments, { op = true }) then
        return failure(
            "SUBAGENT_INVALID_REQUEST",
            "list contains an unknown field; allowed field is op"
        )
    end
    local entries = {}
    for _, entry in ipairs(sorted_entries()) do
        local outcome, reconcile_error = reconcile_entry(entry)
        if outcome == "missing" then
            state.records[entry.subagent_id] = nil
        elseif outcome == nil then
            return failure(reconcile_error.code, reconcile_error.message)
        else
            local summary = {
                subagent_id = entry.subagent_id,
                job_id = entry.job_id,
                label = entry.label,
                state = entry.state,
            }
            if entry.error ~= nil then
                summary.error = entry.error
            end
            entries[#entries + 1] = summary
        end
    end
    local active, finished = active_finished_counts()
    return {
        ok = true,
        entries = entries,
        count = #entries,
        active = active,
        finished = finished,
    }
end

local function handle_cancel(arguments)
    local entry, reply = lookup_entry(arguments)
    if entry == nil then
        return reply
    end
    if spec.TERMINAL_STATES[entry.state] then
        return {
            ok = true,
            subagent_id = entry.subagent_id,
            job_id = entry.job_id,
            cancelled = false,
            state = entry.state,
        }
    end
    local ok_cancel, cancelled = pcall(function()
        return freya.jobs.cancel(entry.job_id)
    end)
    if not ok_cancel then
        local code, message = host_error(cancelled, "SUBAGENT_JOB_REJECTED")
        if code == "JOB_NOT_FOUND" or code == "JOB_REJECTED" then
            state.records[entry.subagent_id] = nil
            return failure(
                "SUBAGENT_UNKNOWN",
                "the subagent is no longer retained by the host job table"
            )
        end
        return failure(code, message)
    end
    if type(cancelled) ~= "boolean" then
        return failure("SUBAGENT_INVALID_RESULT", "the host job cancellation result is malformed")
    end
    local outcome, reconcile_error = reconcile_entry(entry)
    if outcome == "missing" then
        state.records[entry.subagent_id] = nil
        return failure(
            "SUBAGENT_UNKNOWN",
            "the subagent is no longer retained by the host job table"
        )
    end
    if outcome == nil then
        return failure(reconcile_error.code, reconcile_error.message)
    end
    return {
        ok = true,
        subagent_id = entry.subagent_id,
        job_id = entry.job_id,
        cancelled = cancelled,
        state = entry.state,
    }
end

local function handle_clear(arguments)
    if not has_only_fields(arguments, { op = true }) then
        return failure(
            "SUBAGENT_INVALID_REQUEST",
            "clear contains an unknown field; allowed field is op"
        )
    end
    local entries = sorted_entries()
    local cancelled = 0
    for _, entry in ipairs(entries) do
        if spec.ACTIVE_STATES[entry.state] then
            local ok_cancel, result = pcall(function()
                return freya.jobs.cancel(entry.job_id)
            end)
            if ok_cancel and result == true then
                cancelled = cancelled + 1
            end
        end
    end
    local cleared = #entries
    reset_state()
    return {
        ok = true,
        cleared = cleared,
        cancelled = cancelled,
    }
end

local function dispatch(arguments)
    if type(arguments) ~= "table" then
        return failure("SUBAGENT_INVALID_REQUEST", "the subagent service expects an operation table")
    end
    if type(arguments.op) ~= "string" then
        return failure("SUBAGENT_INVALID_REQUEST", "the operation table requires a string op")
    end
    if arguments.op == "submit" then
        return handle_submit(arguments)
    end
    if arguments.op == "fan_out" then
        return handle_fan_out(arguments)
    end
    if arguments.op == "status" then
        return handle_status(arguments)
    end
    if arguments.op == "result" then
        return handle_result(arguments)
    end
    if arguments.op == "list" then
        return handle_list(arguments)
    end
    if arguments.op == "cancel" then
        return handle_cancel(arguments)
    end
    if arguments.op == "clear" then
        return handle_clear(arguments)
    end
    return failure("SUBAGENT_INVALID_REQUEST", "unknown subagent operation")
end

function M.register()
    reset_state()
    freya.context.register_service(SERVICE_NAME, dispatch)
end

return M
