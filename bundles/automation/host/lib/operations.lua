-- Bounded deterministic Automation operations and display summaries.
--
-- This module is package-local app policy. Every operation is deterministic,
-- bounded by the composed input size and performs no model, network, file or
-- host call. The job callback runs on the owning realm owner thread and returns
-- a plain bounded result table; `host/lib/automation.lua` owns all state, job
-- tracking and UI wiring.

local M = {}

M.DEFAULT_OPERATION = "checksum"

M.OPERATIONS = {
    { value = "checksum", label = "Checksum" },
    { value = "words", label = "Word count" },
    { value = "pairs", label = "Parse key=value pairs" },
}

local OPERATION_NAMES = {
    checksum = true,
    words = true,
    pairs = true,
}

local MAX_SUMMARY_BYTES = 512
local MAX_ERROR_MESSAGE_BYTES = 512

function M.is_operation(value)
    return type(value) == "string" and OPERATION_NAMES[value] == true
end

-- Reserves the three-byte ellipsis inside max_bytes and cuts only at a valid
-- UTF-8 boundary, so the result never splits a multi-byte character. Bounds of
-- three bytes or fewer return only ellipsis bytes instead of an invalid prefix.
function M.truncate_utf8(text, max_bytes)
    if max_bytes <= 0 then
        return ""
    end
    if #text <= max_bytes then
        return text
    end
    local ellipsis = "..."
    if max_bytes <= #ellipsis then
        return string.sub(ellipsis, 1, max_bytes)
    end
    local limit = max_bytes - #ellipsis
    while limit > 0 do
        local next_byte = string.byte(text, limit + 1)
        if next_byte == nil or next_byte < 0x80 or next_byte >= 0xC0 then
            break
        end
        limit = limit - 1
    end
    return string.sub(text, 1, limit) .. ellipsis
end

-- Collapses whitespace runs into single spaces and bounds the preview. The
-- preview is used in the bounded job label and the UI input line only.
function M.single_line_preview(text, max_bytes)
    local normalized = string.gsub(text, "%s+", " ")
    normalized = string.gsub(normalized, "^%s+", "")
    normalized = string.gsub(normalized, "%s+$", "")
    if normalized == "" then
        return "(empty)"
    end
    return M.truncate_utf8(normalized, max_bytes)
end

local function parse_pairs(text)
    if text == "" then
        error("AUTOMATION_INVALID_PAIRS: input is empty")
    end
    local keys = {}
    local seen = {}
    for segment in string.gmatch(text .. ";", "([^;]*);") do
        local trimmed = string.match(segment, "^%s*(.-)%s*$")
        if trimmed == "" then
            error("AUTOMATION_INVALID_PAIRS: empty pair segment")
        end
        local raw_key, raw_value = string.match(trimmed, "^([^=]+)=(.*)$")
        if raw_key == nil then
            error("AUTOMATION_INVALID_PAIRS: pair is missing '='")
        end
        local key = string.match(raw_key, "^%s*(.-)%s*$")
        local value = string.match(raw_value, "^%s*(.-)%s*$")
        if key == "" or value == "" then
            error("AUTOMATION_INVALID_PAIRS: pair keys and values must not be empty")
        end
        if seen[key] then
            error("AUTOMATION_INVALID_PAIRS: duplicate key " .. key)
        end
        seen[key] = true
        keys[#keys + 1] = key
    end
    if #keys == 0 then
        error("AUTOMATION_INVALID_PAIRS: input contains no pairs")
    end
    return #keys, table.concat(keys, ",")
end

-- Runs one deterministic bounded operation over `text` and returns its result
-- table. Malformed `pairs` input raises a stable Lua error so the host job
-- primitive records a bounded `CALLBACK_FAILED` failure for that job.
function M.compute(operation, text)
    if operation == "checksum" then
        local hash = 2166136261
        for index = 1, #text do
            hash = ((hash ~ string.byte(text, index)) * 16777619) & 0xffffffff
        end
        return {
            operation = "checksum",
            value = string.format("%08x", hash),
            bytes = #text,
        }
    elseif operation == "words" then
        local words = 0
        for _ in string.gmatch(text, "%S+") do
            words = words + 1
        end
        local lines = 0
        if text ~= "" then
            lines = 1
            for _ in string.gmatch(text, "\n") do
                lines = lines + 1
            end
        end
        return {
            operation = "words",
            words = words,
            lines = lines,
            bytes = #text,
        }
    elseif operation == "pairs" then
        local count, keys = parse_pairs(text)
        return {
            operation = "pairs",
            count = count,
            keys = keys,
        }
    end
    error("AUTOMATION_UNKNOWN_OPERATION: unsupported automation operation")
end

local function is_integer(value)
    return type(value) == "number"
        and value == math.floor(value)
        and value >= -9007199254740992
        and value <= 9007199254740992
end

local function summarize_result(value)
    if type(value) ~= "table" then
        return nil
    end
    local operation = value.operation
    if operation == "checksum" then
        if type(value.value) == "string" and is_integer(value.bytes) then
            return "checksum " .. value.value .. " (" .. tostring(value.bytes) .. " bytes)"
        end
    elseif operation == "words" then
        if is_integer(value.words) and is_integer(value.lines) and is_integer(value.bytes) then
            return tostring(value.words) .. " words, " .. tostring(value.lines) .. " lines, " .. tostring(value.bytes) .. " bytes"
        end
    elseif operation == "pairs" then
        if is_integer(value.count) and type(value.keys) == "string" then
            return tostring(value.count) .. " pairs: " .. value.keys
        end
    end
    local ok_encode, encoded = pcall(freya.json.encode, value)
    if ok_encode and type(encoded) == "string" then
        return M.truncate_utf8(encoded, MAX_SUMMARY_BYTES)
    end
    return nil
end

-- Maps one bounded host job record table into a closed display state and a
-- bounded detail line. Active states carry their state label; succeeded jobs
-- summarize the bounded result value; failed jobs keep the bounded error code
-- and message.
function M.summarize_record(record)
    if type(record) ~= "table" or type(record.state) ~= "string" then
        return "failed", "the host job record is malformed"
    end
    local job_state = record.state
    if job_state == "queued" then
        return "queued", "Queued"
    elseif job_state == "running" then
        return "running", "Running"
    elseif job_state == "cancelling" then
        return "cancelling", "Cancelling"
    elseif job_state == "succeeded" then
        local detail = summarize_result(record.value)
        if detail == nil then
            return "succeeded", "Completed"
        end
        return "succeeded", M.truncate_utf8(detail, MAX_SUMMARY_BYTES)
    elseif job_state == "failed" then
        local code = "JOB_FAILED"
        local message = "the job failed without a diagnostic"
        if type(record.error) == "table" then
            if type(record.error.code) == "string" and #record.error.code > 0 then
                code = record.error.code
            end
            if type(record.error.message) == "string" and #record.error.message > 0 then
                message = record.error.message
            end
        end
        local detail = M.truncate_utf8(code .. ": " .. message, MAX_ERROR_MESSAGE_BYTES)
        return "failed", detail
    elseif job_state == "cancelled" then
        return "cancelled", "Cancelled"
    end
    return M.truncate_utf8(job_state, 64), M.truncate_utf8("State: " .. job_state, MAX_SUMMARY_BYTES)
end

return M
