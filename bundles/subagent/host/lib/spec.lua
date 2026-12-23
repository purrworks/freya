-- Bounded request validation and result shaping for the built-in subagent
-- plugin.
--
-- This module owns the closed subagent spec table, the closed default-loop
-- policy pass-through validation, deterministic job labels and previews and the
-- bounded copies of default-loop results and job failures. It performs no host
-- calls and keeps no state. Every validation failure returns a stable
-- `SUBAGENT_*` code and a bounded message.

local M = {}

M.MAX_TRACKED = 16
M.MAX_FAN_OUT = 8
M.MAX_INPUT_BYTES = 16384
M.MAX_MODEL_BYTES = 256
M.MAX_SYSTEM_BYTES = 16384
M.MAX_PROMPT_CONTEXT_BYTES = 65536
M.MAX_SUBAGENT_ID_BYTES = 128
M.MAX_PREVIEW_BYTES = 64
M.MAX_LABEL_BYTES = 128
M.MAX_RESULT_TEXT_BYTES = 16384
M.MAX_RESULT_MODEL_BYTES = 256
M.MAX_RESULT_MESSAGES = 32
M.MAX_RESULT_MESSAGE_BYTES = 4096
M.MAX_RESULT_TOOL_CALLS = 16
M.MAX_TOOL_CALL_ID_BYTES = 128
M.MAX_TOOL_CALL_NAME_BYTES = 128
M.MAX_TOOL_CALL_ARGUMENTS_BYTES = 1024
M.MAX_ERROR_MESSAGE_BYTES = 1024
M.MAX_JOB_ERROR_MESSAGE_BYTES = 512
M.MAX_CODE_BYTES = 64

M.ACTIVE_STATES = {
    queued = true,
    running = true,
    cancelling = true,
}

M.TERMINAL_STATES = {
    succeeded = true,
    failed = true,
    cancelled = true,
}

local SPEC_FIELDS = {
    input = true,
    model = true,
    system = true,
    prompt_context = true,
    policy = true,
    approval = true,
}

local POLICY_FIELDS = {
    { name = "max_turns", minimum = 1, maximum = 32 },
    { name = "max_messages", minimum = 1, maximum = 128 },
    { name = "max_tool_calls", minimum = 0, maximum = 64 },
    { name = "max_tool_arguments_bytes", minimum = 64, maximum = 16384 },
    { name = "max_tool_result_bytes", minimum = 64, maximum = 65536 },
    { name = "max_total_bytes", minimum = 1024, maximum = 131072 },
    { name = "max_output_tokens", minimum = 1, maximum = 65536 },
}

local POLICY_RANGES = {}
for _, field in ipairs(POLICY_FIELDS) do
    POLICY_RANGES[field.name] = field
end

local function is_integer(value)
    return type(value) == "number"
        and value == math.floor(value)
        and value >= -9007199254740992
        and value <= 9007199254740992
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

function M.extract_code(text)
    local message = tostring(text)
    return string.match(message, "%[([A-Z][A-Z0-9_]*)%]")
end

local function is_whitespace_only(text)
    if text == "" then
        return true
    end
    return string.match(text, "%S") == nil
end

function M.single_line_preview(text)
    local normalized = string.gsub(text, "%s+", " ")
    normalized = string.gsub(normalized, "^%s+", "")
    normalized = string.gsub(normalized, "%s+$", "")
    if normalized == "" then
        return "(empty)"
    end
    return M.truncate_utf8(normalized, M.MAX_PREVIEW_BYTES)
end

local function fail(code, message)
    return nil, {
        code = code,
        message = M.truncate_utf8(tostring(message), M.MAX_ERROR_MESSAGE_BYTES),
    }
end

function M.validate_id(value)
    if type(value) ~= "string" then
        return false, {
            code = "SUBAGENT_INVALID_REQUEST",
            message = "subagent_id must be a string",
        }
    end
    if #value == 0 or #value > M.MAX_SUBAGENT_ID_BYTES then
        return false, {
            code = "SUBAGENT_INVALID_REQUEST",
            message = "subagent_id must contain between 1 and "
                .. tostring(M.MAX_SUBAGENT_ID_BYTES)
                .. " bytes",
        }
    end
    if string.match(value, "^job:[1-9]%d*$") == nil then
        return false, {
            code = "SUBAGENT_INVALID_REQUEST",
            message = "subagent_id must be a job:<n> identity",
        }
    end
    return true
end

local function parse_policy(value)
    if value == nil then
        return nil
    end
    if type(value) ~= "table" then
        return fail("SUBAGENT_INVALID_REQUEST", "spec.policy must be a table")
    end
    for key in pairs(value) do
        if type(key) ~= "string" or POLICY_RANGES[key] == nil then
            return fail("SUBAGENT_INVALID_REQUEST", "spec.policy contains an unknown field")
        end
    end
    local policy = {}
    for _, field in ipairs(POLICY_FIELDS) do
        local raw = value[field.name]
        if raw ~= nil then
            if not is_integer(raw) then
                return fail(
                    "SUBAGENT_INVALID_REQUEST",
                    "spec.policy." .. field.name .. " must be an integer"
                )
            end
            if raw < field.minimum or raw > field.maximum then
                return fail(
                    "SUBAGENT_INVALID_REQUEST",
                    "spec.policy."
                        .. field.name
                        .. " must be between "
                        .. tostring(field.minimum)
                        .. " and "
                        .. tostring(field.maximum)
                )
            end
            policy[field.name] = raw
        end
    end
    return policy
end

-- Validates one closed subagent spec and returns the normalized default-loop
-- request plus bounded display metadata, or `nil, code, message`.
--
-- The spec fields are `input` (required non-whitespace string up to 16384
-- bytes), `model` (required explicit model reference up to 256 bytes),
-- optional `system`, `prompt_context` and `policy` (validated with the same
-- closed ranges as the default loop) and optional `approval` which must be the
-- explicit `"never"` mode because subagent jobs execute the synchronous loop
-- `run` operation. No provider-specific default model is hardcoded.
function M.validate_spec(value)
    if type(value) ~= "table" then
        return fail("SUBAGENT_INVALID_REQUEST", "spec must be a table")
    end
    for key in pairs(value) do
        if type(key) ~= "string" or SPEC_FIELDS[key] ~= true then
            return fail("SUBAGENT_INVALID_REQUEST", "spec contains an unknown field")
        end
    end
    local raw_input = value.input
    if raw_input == nil then
        return fail("SUBAGENT_INVALID_REQUEST", "spec.input is required")
    end
    if type(raw_input) ~= "string" then
        return fail("SUBAGENT_INVALID_REQUEST", "spec.input must be a string")
    end
    if is_whitespace_only(raw_input) then
        return fail("SUBAGENT_EMPTY_INPUT", "spec.input must not be empty")
    end
    if #raw_input > M.MAX_INPUT_BYTES then
        return fail(
            "SUBAGENT_INPUT_TOO_LARGE",
            "spec.input must not exceed " .. tostring(M.MAX_INPUT_BYTES) .. " bytes"
        )
    end
    local raw_model = value.model
    if raw_model == nil then
        return fail("SUBAGENT_INVALID_REQUEST", "spec.model is required")
    end
    if type(raw_model) ~= "string" then
        return fail("SUBAGENT_INVALID_REQUEST", "spec.model must be a string")
    end
    if #raw_model == 0 then
        return fail("SUBAGENT_INVALID_REQUEST", "spec.model must not be empty")
    end
    if #raw_model > M.MAX_MODEL_BYTES then
        return fail(
            "SUBAGENT_MODEL_TOO_LARGE",
            "spec.model must not exceed " .. tostring(M.MAX_MODEL_BYTES) .. " bytes"
        )
    end
    local system = nil
    if value.system ~= nil then
        if type(value.system) ~= "string" then
            return fail("SUBAGENT_INVALID_REQUEST", "spec.system must be a string")
        end
        if #value.system > M.MAX_SYSTEM_BYTES then
            return fail(
                "SUBAGENT_SYSTEM_TOO_LARGE",
                "spec.system must not exceed " .. tostring(M.MAX_SYSTEM_BYTES) .. " bytes"
            )
        end
        system = value.system
    end
    local has_prompt_context = rawget(value, "prompt_context") ~= nil
    local prompt_context = nil
    if has_prompt_context then
        prompt_context = value.prompt_context
        local ok_encode, encoded = pcall(freya.json.encode, prompt_context)
        if not ok_encode or type(encoded) ~= "string" then
            return fail(
                "SUBAGENT_INVALID_REQUEST",
                "spec.prompt_context cannot be encoded: " .. M.truncate_utf8(tostring(encoded), 512)
            )
        end
        if #encoded > M.MAX_PROMPT_CONTEXT_BYTES then
            return fail(
                "SUBAGENT_PROMPT_CONTEXT_TOO_LARGE",
                "spec.prompt_context must not exceed "
                    .. tostring(M.MAX_PROMPT_CONTEXT_BYTES)
                    .. " bytes"
            )
        end
    end
    local policy, policy_error = parse_policy(value.policy)
    if policy == nil and policy_error ~= nil then
        return nil, policy_error
    end
    local has_approval = rawget(value, "approval") ~= nil
    if has_approval and value.approval ~= "never" then
        return fail(
            "SUBAGENT_APPROVAL_UNSUPPORTED",
            "subagent jobs execute the synchronous default-loop run operation and support only approval = \"never\""
        )
    end
    local request = {
        input = raw_input,
        model = raw_model,
        approval = "never",
    }
    if system ~= nil then
        request.system = system
    end
    if has_prompt_context then
        request.prompt_context = prompt_context
    end
    if policy ~= nil then
        request.policy = policy
    end
    local preview = M.single_line_preview(raw_input)
    return request, {
        label = M.truncate_utf8("subagent: " .. preview, M.MAX_LABEL_BYTES),
        input_preview = preview,
        model = raw_model,
    }
end

local function array_count(value, what)
    if type(value) ~= "table" then
        return nil, what .. " must be an array"
    end
    local count = 0
    local maximum = 0
    for key in pairs(value) do
        if not is_integer(key) or key < 1 then
            return nil, what .. " must be an array"
        end
        count = count + 1
        if key > maximum then
            maximum = key
        end
    end
    if maximum ~= count then
        return nil, what .. " must be a sequential array"
    end
    return count
end

local function copy_message(message, what)
    if type(message) ~= "table" then
        return nil, what .. " must be a table"
    end
    local role = message.role
    if role == "user" then
        if type(message.text) ~= "string" then
            return nil, what .. " user text must be a string"
        end
        return {
            role = "user",
            text = M.truncate_utf8(message.text, M.MAX_RESULT_MESSAGE_BYTES),
        }
    end
    if role == "assistant" then
        if type(message.text) ~= "string" then
            return nil, what .. " assistant text must be a string"
        end
        local copy = {
            role = "assistant",
            text = M.truncate_utf8(message.text, M.MAX_RESULT_MESSAGE_BYTES),
        }
        if message.tool_calls ~= nil then
            local count, count_error = array_count(message.tool_calls, what .. " assistant tool_calls")
            if count == nil then
                return nil, count_error
            end
            local calls = {}
            local limit = math.min(count, M.MAX_RESULT_TOOL_CALLS)
            for index = 1, limit do
                local call = message.tool_calls[index]
                if type(call) ~= "table"
                    or type(call.id) ~= "string"
                    or type(call.name) ~= "string"
                    or (call.arguments ~= nil and type(call.arguments) ~= "string")
                then
                    return nil, what .. " assistant tool call is malformed"
                end
                calls[index] = {
                    id = M.truncate_utf8(call.id, M.MAX_TOOL_CALL_ID_BYTES),
                    name = M.truncate_utf8(call.name, M.MAX_TOOL_CALL_NAME_BYTES),
                    arguments = M.truncate_utf8(call.arguments or "", M.MAX_TOOL_CALL_ARGUMENTS_BYTES),
                }
            end
            if #calls > 0 then
                copy.tool_calls = calls
            end
        end
        return copy
    end
    if role == "tool" then
        if type(message.call_id) ~= "string"
            or type(message.name) ~= "string"
            or type(message.content) ~= "string"
        then
            return nil, what .. " tool message is malformed"
        end
        return {
            role = "tool",
            call_id = M.truncate_utf8(message.call_id, M.MAX_TOOL_CALL_ID_BYTES),
            name = M.truncate_utf8(message.name, M.MAX_TOOL_CALL_NAME_BYTES),
            content = M.truncate_utf8(message.content, M.MAX_RESULT_MESSAGE_BYTES),
        }
    end
    return nil, what .. " role is not recognized"
end

-- Copies one completed default-loop result into a bounded closed table.
-- Returns `nil, "SUBAGENT_INVALID_RESULT", message` for a malformed result.
function M.bound_loop_result(value)
    if type(value) ~= "table" then
        return fail("SUBAGENT_INVALID_RESULT", "the default loop result must be a table")
    end
    if value.ok ~= true or value.stop_reason ~= "completed" then
        return fail(
            "SUBAGENT_INVALID_RESULT",
            "the default loop result must be a completed successful loop result"
        )
    end
    if type(value.text) ~= "string" or type(value.model) ~= "string" then
        return fail("SUBAGENT_INVALID_RESULT", "the default loop result text or model is malformed")
    end
    if not is_integer(value.turns)
        or not is_integer(value.tool_calls)
        or not is_integer(value.hook_failures)
    then
        return fail("SUBAGENT_INVALID_RESULT", "the default loop result counters are malformed")
    end
    local count, count_error = array_count(value.messages, "the default loop result messages")
    if count == nil then
        return fail("SUBAGENT_INVALID_RESULT", count_error)
    end
    local messages = {}
    local limit = math.min(count, M.MAX_RESULT_MESSAGES)
    for index = 1, limit do
        local copy, message_error = copy_message(
            value.messages[index],
            "the default loop result message " .. tostring(index)
        )
        if copy == nil then
            return fail("SUBAGENT_INVALID_RESULT", message_error)
        end
        messages[index] = copy
    end
    return {
        ok = true,
        stop_reason = "completed",
        text = M.truncate_utf8(value.text, M.MAX_RESULT_TEXT_BYTES),
        model = M.truncate_utf8(value.model, M.MAX_RESULT_MODEL_BYTES),
        turns = value.turns,
        tool_calls = value.tool_calls,
        hook_failures = value.hook_failures,
        messages = messages,
    }
end

-- Normalizes one authoritative host job failure into a bounded `SUBAGENT_*`
-- service error when the job callback marker is present, plus the raw bounded
-- host job error. Non-marker failures keep the host code.
function M.normalize_job_failure(raw_code, raw_message)
    local code = "CALLBACK_FAILED"
    if type(raw_code) == "string" and #raw_code > 0 then
        code = M.truncate_utf8(raw_code, M.MAX_CODE_BYTES)
    end
    local message = "the subagent job failed without a diagnostic"
    if type(raw_message) == "string" and #raw_message > 0 then
        message = raw_message
    end
    local job_error = {
        code = code,
        message = M.truncate_utf8(message, M.MAX_JOB_ERROR_MESSAGE_BYTES),
    }
    local extracted, rest = string.match(message, "%[([A-Z][A-Z0-9_]*)%]%s*(.*)")
    if extracted ~= nil and string.sub(extracted, 1, 9) == "SUBAGENT_" then
        local detail = rest
        if detail == nil or detail == "" then
            detail = message
        end
        return {
            code = M.truncate_utf8(extracted, M.MAX_CODE_BYTES),
            message = M.truncate_utf8(detail, M.MAX_ERROR_MESSAGE_BYTES),
        }, job_error
    end
    return {
        code = code,
        message = M.truncate_utf8(message, M.MAX_ERROR_MESSAGE_BYTES),
    }, job_error
end

return M
