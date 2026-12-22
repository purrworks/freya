-- Bounded generic default agent loop.
--
-- This module holds all agent-loop policy for the built-in default-loop
-- plugin. It does not hardcode dates, environment notes or plugin-specific
-- prompt text: the system prompt is the explicit request system text plus the
-- active `freya.prompt` sections collected in host-determined order, and all
-- model, tool, hook, steer and approval behaviour goes through the generic
-- `freya.*` SDK.

local M = {}

local MAX_INPUT_BYTES = 16384
local MAX_SYSTEM_BYTES = 16384
local MAX_SYSTEM_COMBINED_BYTES = 96 * 1024
local MAX_MODEL_BYTES = 256
local MAX_PROMPT_CONTEXT_BYTES = 65536
local MAX_TOOL_NAME_BYTES = 128

local BEFORE_MODEL_HOOK = "freya.default_loop.before_model"
local AFTER_MODEL_HOOK = "freya.default_loop.after_model"
local BEFORE_TOOL_HOOK = "freya.default_loop.before_tool"
local AFTER_TOOL_HOOK = "freya.default_loop.after_tool"

local JSON_NULL = "null"

local function is_integer(value)
    return type(value) == "number"
        and value == math.floor(value)
        and value >= -9007199254740992
        and value <= 9007199254740992
end

-- Reserves the three-byte ellipsis inside max_bytes and cuts only at a valid
-- UTF-8 boundary, so the result never splits a multi-byte character. Bounds of
-- three bytes or fewer return only ellipsis bytes instead of an invalid prefix.
local function truncate_utf8(text, max_bytes)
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

local function extract_code(message)
    local text = tostring(message)
    local code = string.match(text, "%[([A-Z][A-Z0-9_]*)%]")
    return code
end

local function is_cancellation(message)
    local code = extract_code(message)
    return code == "CANCELLED"
        or code == "REALM_CLOSED"
        or code == "INTERACTION_CANCELLED"
end

local function make_error(code, message)
    return {
        code = code,
        message = truncate_utf8(tostring(message), 1024),
    }
end

local function stop(stop_reason, code, message)
    return {
        stop_reason = stop_reason,
        error = make_error(code, message),
    }
end

local function cancelled(message)
    return stop("cancelled", "LOOP_CANCELLED", tostring(message))
end

local function detail_failure(message)
    if is_cancellation(message) then
        return cancelled(message)
    end
    return nil
end

local function check_table(value, what)
    if type(value) ~= "table" then
        return nil, what .. " must be a table"
    end
    return value
end

local function check_closed(value, allowed, what)
    local table_value, error = check_table(value, what)
    if table_value == nil then
        return nil, error
    end
    for key in pairs(table_value) do
        if type(key) ~= "string" or allowed[key] == nil then
            return nil, what .. " contains an unknown field"
        end
    end
    return table_value
end

local function check_string(value, what, min_bytes, max_bytes)
    if type(value) ~= "string" then
        return nil, what .. " must be a string"
    end
    if #value < min_bytes or #value > max_bytes then
        return nil, what .. " must contain between " .. tostring(min_bytes) .. " and " .. tostring(max_bytes) .. " bytes"
    end
    return value
end

local function check_integer(value, what, minimum, maximum)
    if not is_integer(value) then
        return nil, what .. " must be an integer"
    end
    if value < minimum or value > maximum then
        return nil, what .. " must be between " .. tostring(minimum) .. " and " .. tostring(maximum)
    end
    return value
end

local function check_string_array(value, what, minimum, maximum)
    local table_value, error = check_table(value, what)
    if table_value == nil then
        return nil, error
    end
    local count = 0
    for key, item in pairs(table_value) do
        if not is_integer(key) or key < 1 then
            return nil, what .. " must be an array of strings"
        end
        if type(item) ~= "string" or #item == 0 or #item > MAX_TOOL_NAME_BYTES then
            return nil, what .. " entries must be bounded non-empty strings"
        end
        count = count + 1
    end
    if count < minimum or count > maximum then
        return nil, what .. " must contain between " .. tostring(minimum) .. " and " .. tostring(maximum) .. " entries"
    end
    for index = 1, count do
        if table_value[index] == nil then
            return nil, what .. " must be a sequential array"
        end
    end
    return table_value
end

local function parse_policy(value)
    local policy = {
        max_turns = 8,
        max_messages = 32,
        max_tool_calls = 16,
        max_tool_arguments_bytes = 4096,
        max_tool_result_bytes = 16384,
        max_total_bytes = 65536,
        max_output_tokens = nil,
    }
    if value == nil then
        return policy
    end
    local table_value, error = check_closed(
        value,
        {
            max_turns = true,
            max_messages = true,
            max_tool_calls = true,
            max_tool_arguments_bytes = true,
            max_tool_result_bytes = true,
            max_total_bytes = true,
            max_output_tokens = true,
        },
        "policy"
    )
    if table_value == nil then
        return nil, error
    end
    local field = table_value.max_turns
    if field ~= nil then
        local parsed, field_error = check_integer(field, "policy.max_turns", 1, 32)
        if parsed == nil then
            return nil, field_error
        end
        policy.max_turns = parsed
    end
    field = table_value.max_messages
    if field ~= nil then
        local parsed, field_error = check_integer(field, "policy.max_messages", 1, 128)
        if parsed == nil then
            return nil, field_error
        end
        policy.max_messages = parsed
    end
    field = table_value.max_tool_calls
    if field ~= nil then
        local parsed, field_error = check_integer(field, "policy.max_tool_calls", 0, 64)
        if parsed == nil then
            return nil, field_error
        end
        policy.max_tool_calls = parsed
    end
    field = table_value.max_tool_arguments_bytes
    if field ~= nil then
        local parsed, field_error = check_integer(field, "policy.max_tool_arguments_bytes", 64, 16384)
        if parsed == nil then
            return nil, field_error
        end
        policy.max_tool_arguments_bytes = parsed
    end
    field = table_value.max_tool_result_bytes
    if field ~= nil then
        local parsed, field_error = check_integer(field, "policy.max_tool_result_bytes", 64, 65536)
        if parsed == nil then
            return nil, field_error
        end
        policy.max_tool_result_bytes = parsed
    end
    field = table_value.max_total_bytes
    if field ~= nil then
        local parsed, field_error = check_integer(field, "policy.max_total_bytes", 1024, 131072)
        if parsed == nil then
            return nil, field_error
        end
        policy.max_total_bytes = parsed
    end
    field = table_value.max_output_tokens
    if field ~= nil then
        local parsed, field_error = check_integer(field, "policy.max_output_tokens", 1, 65536)
        if parsed == nil then
            return nil, field_error
        end
        policy.max_output_tokens = parsed
    end
    return policy
end

local function parse_approval(value)
    if value == nil then
        return { mode = "never", tools = {} }
    end
    if type(value) == "string" then
        if value == "never" then
            return { mode = "never", tools = {} }
        end
        if value == "always" then
            return { mode = "always", tools = {} }
        end
        return nil, "approval must be \"never\", \"always\" or { tool_names = [...] }"
    end
    local table_value, error = check_closed(value, { tool_names = true }, "approval")
    if table_value == nil then
        return nil, error
    end
    local names, names_error = check_string_array(table_value.tool_names, "approval.tool_names", 1, 32)
    if names == nil then
        return nil, names_error
    end
    local tools = {}
    for _, name in ipairs(names) do
        tools[name] = true
    end
    return { mode = "tools", tools = tools }
end

function M.validate_request(value, allow_async_approval)
    local table_value, error = check_closed(
        value,
        {
            input = true,
            model = true,
            system = true,
            prompt_context = true,
            policy = true,
            approval = true,
        },
        "request"
    )
    if table_value == nil then
        return nil, make_error("LOOP_INVALID_REQUEST", error)
    end
    local input, input_error = check_string(table_value.input, "request.input", 1, MAX_INPUT_BYTES)
    if input == nil then
        return nil, make_error("LOOP_INVALID_REQUEST", input_error)
    end
    local model, model_error = check_string(table_value.model, "request.model", 1, MAX_MODEL_BYTES)
    if model == nil then
        return nil, make_error("LOOP_INVALID_REQUEST", model_error)
    end
    local system = ""
    if table_value.system ~= nil then
        local parsed, system_error = check_string(table_value.system, "request.system", 0, MAX_SYSTEM_BYTES)
        if parsed == nil then
            return nil, make_error("LOOP_INVALID_REQUEST", system_error)
        end
        system = parsed
    end
    local policy, policy_error = parse_policy(table_value.policy)
    if policy == nil then
        return nil, make_error("LOOP_INVALID_REQUEST", policy_error)
    end
    local approval, approval_error = parse_approval(table_value.approval)
    if approval == nil then
        return nil, make_error("LOOP_INVALID_REQUEST", approval_error)
    end
    if not allow_async_approval and approval.mode ~= "never" then
        return nil, make_error(
            "LOOP_APPROVAL_UNSUPPORTED",
            "the synchronous run operation supports only approval = \"never\"; use start for approval policies"
        )
    end
    local prompt_context = { input = input }
    if rawget(table_value, "prompt_context") ~= nil then
        prompt_context = table_value.prompt_context
    end
    local ok_encode, encoded_context = pcall(freya.json.encode, prompt_context)
    if not ok_encode then
        return nil, make_error("LOOP_INVALID_REQUEST", "request.prompt_context cannot be encoded: " .. tostring(encoded_context))
    end
    if #encoded_context > MAX_PROMPT_CONTEXT_BYTES then
        return nil, make_error("LOOP_INVALID_REQUEST", "request.prompt_context must not exceed 65536 bytes")
    end
    return {
        input = input,
        model = model,
        system = system,
        prompt_context = prompt_context,
        policy = policy,
        approval = approval,
    }
end

local function make_result(state, stop_reason, ok, text, error)
    return {
        ok = ok,
        stop_reason = stop_reason,
        text = text or "",
        model = state.model,
        turns = state.turns,
        tool_calls = state.tool_calls,
        messages = state.messages,
        hook_failures = state.hook_failures,
        error = error,
    }
end

local function limit_result(state, stop_reason, code, message)
    return make_result(state, stop_reason, false, state.last_text, make_error(code, message))
end

local function append_message(state, message)
    if #state.messages + 1 > state.policy.max_messages then
        return limit_result(
            state,
            "max_messages",
            "LOOP_MAX_MESSAGES",
            "the loop transcript reached the configured message limit of " .. tostring(state.policy.max_messages)
        )
    end
    local ok, encoded = pcall(freya.json.encode, message)
    if not ok then
        return make_result(
            state,
            "error",
            false,
            state.last_text,
            make_error("LOOP_MESSAGE_INVALID", "a loop message could not be encoded: " .. tostring(encoded))
        )
    end
    if state.total_bytes + #encoded > state.policy.max_total_bytes then
        return limit_result(
            state,
            "max_bytes",
            "LOOP_MAX_BYTES",
            "the loop transcript reached the configured byte limit of " .. tostring(state.policy.max_total_bytes)
        )
    end
    state.total_bytes = state.total_bytes + #encoded
    state.messages[#state.messages + 1] = message
    return nil
end

local function render_transcript(messages)
    local parts = {}
    for _, message in ipairs(messages) do
        if message.role == "user" then
            parts[#parts + 1] = "user: " .. message.text
        elseif message.role == "assistant" then
            local line = "assistant: " .. message.text
            if message.tool_calls ~= nil then
                for _, call in ipairs(message.tool_calls) do
                    line = line
                        .. "\ntool_call "
                        .. call.id
                        .. " "
                        .. call.name
                        .. " "
                        .. call.arguments
                end
            end
            parts[#parts + 1] = line
        elseif message.role == "tool" then
            parts[#parts + 1] = "tool_result " .. message.call_id .. " " .. message.name .. ": " .. message.content
        end
    end
    return table.concat(parts, "\n")
end

local function collect_sections(prompt_context)
    local ok, report = pcall(freya.prompt.collect, prompt_context)
    if not ok then
        local cancellation = detail_failure(report)
        if cancellation ~= nil then
            return nil, cancellation
        end
        return nil, stop("error", "LOOP_PROMPT_FAILED", "prompt collection failed: " .. tostring(report))
    end
    if type(report) ~= "table" or type(report.sections) ~= "table" then
        return nil, stop("error", "LOOP_PROMPT_FAILED", "prompt collection returned a malformed report")
    end
    local parts = {}
    for _, section in ipairs(report.sections) do
        if type(section) ~= "table" or type(section.text) ~= "string" then
            return nil, stop("error", "LOOP_PROMPT_FAILED", "prompt collection returned a malformed section")
        end
        parts[#parts + 1] = section.text
    end
    return table.concat(parts, "\n\n")
end

local function invoke_hook(state, name, mode, payload)
    local ok, report = pcall(freya.hooks.invoke, name, mode, payload)
    if not ok then
        local cancellation = detail_failure(report)
        if cancellation ~= nil then
            return nil, cancellation
        end
        return nil, stop(
            "error",
            "LOOP_HOOK_FAILED",
            "the " .. name .. " " .. mode .. " hook invocation failed: " .. tostring(report)
        )
    end
    if type(report) ~= "table"
        or not is_integer(report.invoked)
        or type(report.stopped) ~= "boolean"
        or type(report.failures) ~= "table"
    then
        return nil, stop("error", "LOOP_HOOK_FAILED", "the backend hook report is malformed")
    end
    state.hook_failures = state.hook_failures + #report.failures
    return report
end

local function transform_model_payload(report, original, turn, policy)
    if report.invoked == 0 then
        return original
    end
    local replacement, error = check_closed(
        report.payload,
        { turn = true, model = true, prompt = true, system = true },
        "before_model replacement payload"
    )
    if replacement == nil then
        return nil, stop("error", "LOOP_HOOK_INVALID", error)
    end
    local payload_turn = check_integer(replacement.turn, "before_model turn", 1, 32)
    if payload_turn == nil or payload_turn ~= turn then
        return nil, stop("error", "LOOP_HOOK_INVALID", "before_model turn must match the active turn")
    end
    local model, model_error = check_string(replacement.model, "before_model model", 1, MAX_MODEL_BYTES)
    if model == nil then
        return nil, stop("error", "LOOP_HOOK_INVALID", model_error)
    end
    local prompt, prompt_error = check_string(replacement.prompt, "before_model prompt", 0, policy.max_total_bytes)
    if prompt == nil then
        return nil, stop("error", "LOOP_HOOK_INVALID", prompt_error)
    end
    local system, system_error = check_string(replacement.system, "before_model system", 0, MAX_SYSTEM_COMBINED_BYTES)
    if system == nil then
        return nil, stop("error", "LOOP_HOOK_INVALID", system_error)
    end
    return { turn = turn, model = model, prompt = prompt, system = system }
end

local function transform_tool_payload(report, original, turn)
    if report.invoked == 0 then
        return original
    end
    local replacement, error = check_closed(
        report.payload,
        { turn = true, call_id = true, tool = true, arguments = true },
        "before_tool replacement payload"
    )
    if replacement == nil then
        return nil, stop("error", "LOOP_HOOK_INVALID", error)
    end
    local payload_turn = check_integer(replacement.turn, "before_tool turn", 1, 32)
    if payload_turn == nil or payload_turn ~= turn then
        return nil, stop("error", "LOOP_HOOK_INVALID", "before_tool turn must match the active turn")
    end
    if replacement.call_id ~= original.call_id then
        return nil, stop("error", "LOOP_HOOK_INVALID", "before_tool call_id must not change")
    end
    local tool, tool_error = check_string(replacement.tool, "before_tool tool", 1, MAX_TOOL_NAME_BYTES)
    if tool == nil then
        return nil, stop("error", "LOOP_HOOK_INVALID", tool_error)
    end
    return {
        turn = turn,
        call_id = original.call_id,
        tool = tool,
        arguments = replacement.arguments,
    }
end

local function parse_intercept_decision(report)
    if not report.stopped then
        return { action = "continue" }
    end
    local decision, error = check_closed(
        report.payload,
        { action = true, code = true, message = true },
        "before_tool intercept payload"
    )
    if decision == nil then
        return nil, error
    end
    if decision.action ~= "deny" and decision.action ~= "continue" then
        return nil, "before_tool intercept action must be \"deny\" or \"continue\""
    end
    if decision.code ~= nil then
        local _, code_error = check_string(decision.code, "before_tool intercept code", 1, 64)
        if code_error ~= nil then
            return nil, code_error
        end
    end
    if decision.message ~= nil then
        local _, message_error = check_string(decision.message, "before_tool intercept message", 1, 512)
        if message_error ~= nil then
            return nil, message_error
        end
    end
    return decision
end

local function drain_steer(state)
    if not state.has_run then
        return nil
    end
    while true do
        local ok, input = pcall(freya.run.take_input)
        if not ok then
            local text = tostring(input)
            local code = extract_code(text)
            if code == "RUN_INPUT_REJECTED" then
                return nil
            end
            if is_cancellation(text) then
                return cancelled(text)
            end
            return stop("error", "LOOP_STEER_FAILED", "consuming steer input failed: " .. text)
        end
        if input == nil then
            return nil
        end
        local text = input
        if type(input) ~= "string" then
            local encoded_ok, encoded = pcall(freya.json.encode, input)
            if not encoded_ok then
                return stop("error", "LOOP_STEER_INVALID", "the steer input could not be encoded")
            end
            text = encoded
        end
        local append_error = append_message(state, { role = "user", text = text })
        if append_error ~= nil then
            return append_error
        end
    end
end

local function tool_error_content(code, message)
    local payload = {
        ok = false,
        error = {
            code = code,
            message = truncate_utf8(tostring(message), 512),
        },
    }
    local ok, encoded = pcall(freya.json.encode, payload)
    if not ok then
        return JSON_NULL, payload
    end
    return encoded, payload
end

local function after_tool_observe(state, turn, call_id, tool_name, ok, error_code, error_message, result_bytes)
    local payload = {
        turn = turn,
        call_id = call_id,
        tool = tool_name,
        ok = ok,
    }
    if error_code ~= nil then
        payload.code = error_code
        payload.message = truncate_utf8(tostring(error_message), 512)
    end
    if result_bytes ~= nil then
        payload.result_bytes = result_bytes
    end
    local report, hook_error = invoke_hook(state, AFTER_TOOL_HOOK, "observe", payload)
    if hook_error ~= nil then
        return hook_error
    end
    local _ = report
    return nil
end

local function finish_tool_message(state, turn, call_id, tool_name, content, error_code, error_message, result_bytes)
    local observe_error = after_tool_observe(
        state,
        turn,
        call_id,
        tool_name,
        error_code == nil,
        error_code,
        error_message,
        result_bytes
    )
    if observe_error ~= nil then
        return observe_error
    end
    return append_message(state, {
        role = "tool",
        call_id = call_id,
        name = tool_name,
        content = content,
    })
end

local function run_tool_call(state, turn, call)
    local call_id = call.id
    local tool_name = call.name
    local arguments = call.arguments
    if not call.name_valid then
        local content, _ = tool_error_content("LOOP_TOOL_INVALID_CALL", "the model tool call has an invalid tool name")
        return finish_tool_message(
            state,
            turn,
            call_id,
            tool_name,
            content,
            "LOOP_TOOL_INVALID_CALL",
            "the model tool call has an invalid tool name",
            nil
        )
    end
    local ok_encode, encoded_arguments = pcall(freya.json.encode, arguments)
    if not ok_encode then
        local content, _ = tool_error_content("TOOL_INVALID_ARGUMENTS", "tool arguments could not be encoded")
        return finish_tool_message(
            state,
            turn,
            call_id,
            tool_name,
            content,
            "TOOL_INVALID_ARGUMENTS",
            "tool arguments could not be encoded",
            nil
        )
    end
    if #encoded_arguments > state.policy.max_tool_arguments_bytes then
        local message = "tool arguments exceed " .. tostring(state.policy.max_tool_arguments_bytes) .. " bytes"
        local content, _ = tool_error_content("TOOL_INVALID_ARGUMENTS", message)
        return finish_tool_message(
            state,
            turn,
            call_id,
            tool_name,
            content,
            "TOOL_INVALID_ARGUMENTS",
            message,
            nil
        )
    end
    local original_payload = {
        turn = turn,
        call_id = call_id,
        tool = tool_name,
    }
    if arguments ~= nil then
        original_payload.arguments = arguments
    end
    local report, hook_error = invoke_hook(state, BEFORE_TOOL_HOOK, "transform", original_payload)
    if hook_error ~= nil then
        return hook_error
    end
    local transformed, transform_error = transform_tool_payload(report, original_payload, turn)
    if transform_error ~= nil then
        return transform_error
    end
    tool_name = transformed.tool
    arguments = transformed.arguments
    ok_encode, encoded_arguments = pcall(freya.json.encode, arguments)
    if not ok_encode then
        local content, _ = tool_error_content("TOOL_INVALID_ARGUMENTS", "tool arguments could not be encoded")
        return finish_tool_message(
            state,
            turn,
            call_id,
            tool_name,
            content,
            "TOOL_INVALID_ARGUMENTS",
            "tool arguments could not be encoded",
            nil
        )
    end
    if #encoded_arguments > state.policy.max_tool_arguments_bytes then
        local message = "tool arguments exceed " .. tostring(state.policy.max_tool_arguments_bytes) .. " bytes"
        local content, _ = tool_error_content("TOOL_INVALID_ARGUMENTS", message)
        return finish_tool_message(
            state,
            turn,
            call_id,
            tool_name,
            content,
            "TOOL_INVALID_ARGUMENTS",
            message,
            nil
        )
    end
    local intercept_payload = {
        turn = turn,
        call_id = call_id,
        tool = tool_name,
    }
    if arguments ~= nil then
        intercept_payload.arguments = arguments
    end
    report, hook_error = invoke_hook(state, BEFORE_TOOL_HOOK, "intercept", intercept_payload)
    if hook_error ~= nil then
        return hook_error
    end
    local decision, decision_error = parse_intercept_decision(report)
    if decision == nil then
        return stop("error", "LOOP_HOOK_INVALID", decision_error)
    end
    if decision.action == "deny" then
        local code = decision.code or "HOOK_INTERCEPTED"
        local message = decision.message or "tool call intercepted by before_tool hook"
        local content, _ = tool_error_content(code, message)
        return finish_tool_message(state, turn, call_id, tool_name, content, code, message, nil)
    end
    local needs_approval = state.approval.mode == "always"
        or (state.approval.mode == "tools" and state.approval.tools[tool_name] == true)
    if needs_approval then
        local body = "Tool arguments: " .. encoded_arguments
        if #encoded_arguments > 2048 then
            body = "Tool arguments omitted (" .. tostring(#encoded_arguments) .. " bytes)"
        end
        local approval_payload = {
            call_id = call_id,
            tool = tool_name,
        }
        if arguments ~= nil then
            approval_payload.arguments = arguments
        end
        local ok_approval, reply = pcall(function()
            return freya.approval.request({
                title = "Approve tool call: " .. tool_name,
                body = body,
                payload = approval_payload,
            })
        end)
        if not ok_approval then
            local text = tostring(reply)
            local cancellation = detail_failure(text)
            if cancellation ~= nil then
                return cancellation
            end
            return stop("error", "LOOP_APPROVAL_FAILED", "the tool approval request failed: " .. text)
        end
        if type(reply) ~= "table" or type(reply.decision) ~= "string" then
            return stop("error", "LOOP_APPROVAL_FAILED", "the approval response is malformed")
        end
        if reply.decision == "cancel" then
            return make_result(
                state,
                "approval_cancelled",
                false,
                state.last_text,
                make_error("LOOP_APPROVAL_CANCELLED", "the tool call approval was cancelled")
            )
        end
        if reply.decision == "deny" then
            local message = "tool call denied by approval"
            local content, _ = tool_error_content("TOOL_DENIED", message)
            return finish_tool_message(state, turn, call_id, tool_name, content, "TOOL_DENIED", message, nil)
        end
        if reply.decision ~= "approve" then
            return stop("error", "LOOP_APPROVAL_FAILED", "the approval decision is not recognized")
        end
    end
    local ok_invoke, result = pcall(freya.tools.invoke, tool_name, arguments)
    if not ok_invoke then
        local text = tostring(result)
        if is_cancellation(text) then
            return cancelled(text)
        end
        local code = extract_code(text) or "TOOL_FAILED"
        local content, _ = tool_error_content(code, text)
        return finish_tool_message(state, turn, call_id, tool_name, content, code, text, nil)
    end
    local ok_result, encoded_result = pcall(freya.json.encode, { ok = true, value = result })
    if not ok_result then
        local content, _ = tool_error_content("LOOP_TOOL_RESULT_INVALID", "the tool result could not be encoded")
        return finish_tool_message(
            state,
            turn,
            call_id,
            tool_name,
            content,
            "LOOP_TOOL_RESULT_INVALID",
            "the tool result could not be encoded",
            nil
        )
    end
    if #encoded_result > state.policy.max_tool_result_bytes then
        local message = "the tool result exceeds " .. tostring(state.policy.max_tool_result_bytes) .. " bytes"
        local content, _ = tool_error_content("LOOP_TOOL_RESULT_TOO_LARGE", message)
        return finish_tool_message(
            state,
            turn,
            call_id,
            tool_name,
            content,
            "LOOP_TOOL_RESULT_TOO_LARGE",
            message,
            nil
        )
    end
    return finish_tool_message(state, turn, call_id, tool_name, encoded_result, nil, nil, #encoded_result)
end

local function stop_result_error(state, stop_reason, code, message)
    return make_result(state, stop_reason, false, state.last_text, make_error(code, message))
end

function M.run(request)
    local state = {
        messages = {},
        total_bytes = 0,
        policy = request.policy,
        approval = request.approval,
        model = request.model,
        turns = 0,
        tool_calls = 0,
        hook_failures = 0,
        last_text = "",
        has_run = freya.run.id() ~= nil,
    }
    local append_error = append_message(state, { role = "user", text = request.input })
    if append_error ~= nil then
        return append_error
    end
    local sections, sections_error = collect_sections(request.prompt_context)
    if sections_error ~= nil then
        return make_result(
            state,
            sections_error.stop_reason,
            false,
            state.last_text,
            sections_error.error
        )
    end
    local base_system = request.system
    local system = base_system
    if sections ~= "" then
        if system ~= "" then
            system = system .. "\n\n" .. sections
        else
            system = sections
        end
    end
    if #system > MAX_SYSTEM_COMBINED_BYTES then
        return stop_result_error(
            state,
            "error",
            "LOOP_MAX_BYTES",
            "the assembled system prompt exceeds " .. tostring(MAX_SYSTEM_COMBINED_BYTES) .. " bytes"
        )
    end
    while true do
        if state.turns >= state.policy.max_turns then
            return limit_result(
                state,
                "max_turns",
                "LOOP_MAX_TURNS",
                "the loop reached the configured turn limit of " .. tostring(state.policy.max_turns)
            )
        end
        local steer_error = drain_steer(state)
        if steer_error ~= nil then
            if steer_error.ok ~= nil then
                return steer_error
            end
            return make_result(state, steer_error.stop_reason, false, state.last_text, steer_error.error)
        end
        state.turns = state.turns + 1
        local turn = state.turns
        local prompt = render_transcript(state.messages)
        if #prompt > state.policy.max_total_bytes then
            return limit_result(
                state,
                "max_bytes",
                "LOOP_MAX_BYTES",
                "the rendered model prompt exceeds the configured byte limit of " .. tostring(state.policy.max_total_bytes)
            )
        end
        local original_model_payload = {
            turn = turn,
            model = state.model,
            prompt = prompt,
            system = system,
        }
        local report, hook_error = invoke_hook(state, BEFORE_MODEL_HOOK, "transform", original_model_payload)
        if hook_error ~= nil then
            return make_result(state, hook_error.stop_reason, false, state.last_text, hook_error.error)
        end
        local model_payload, model_payload_error = transform_model_payload(
            report,
            original_model_payload,
            turn,
            state.policy
        )
        if model_payload_error ~= nil then
            return make_result(state, model_payload_error.stop_reason, false, state.last_text, model_payload_error.error)
        end
        state.model = model_payload.model
        local request_table = {
            prompt = model_payload.prompt,
            model = model_payload.model,
        }
        if model_payload.system ~= "" then
            request_table.system = model_payload.system
        end
        if state.policy.max_output_tokens ~= nil then
            request_table.max_output_tokens = state.policy.max_output_tokens
        end
        local ok_generate, response = pcall(freya.llm.generate, request_table)
        if not ok_generate then
            local text = tostring(response)
            if is_cancellation(text) then
                return make_result(state, "cancelled", false, state.last_text, make_error("LOOP_CANCELLED", text))
            end
            return make_result(
                state,
                "error",
                false,
                state.last_text,
                make_error("LOOP_MODEL_FAILED", "the model call failed: " .. text)
            )
        end
        if type(response) ~= "table"
            or type(response.text) ~= "string"
            or type(response.model) ~= "string"
            or type(response.finish) ~= "string"
            or type(response.tool_calls) ~= "table"
        then
            return make_result(
                state,
                "error",
                false,
                state.last_text,
                make_error("LOOP_MODEL_INVALID", "the model response is malformed")
            )
        end
        state.model = response.model
        state.last_text = response.text
        local normalized_calls = {}
        for index, call in ipairs(response.tool_calls) do
            if type(call) ~= "table" then
                return make_result(
                    state,
                    "error",
                    false,
                    state.last_text,
                    make_error("LOOP_MODEL_INVALID", "a model tool call is malformed")
                )
            end
            local call_id = ""
            if type(call.id) == "string" and #call.id > 0 then
                call_id = truncate_utf8(call.id, 128)
            else
                call_id = "call." .. tostring(turn) .. "." .. tostring(index)
            end
            local name = ""
            if type(call.name) == "string" then
                name = call.name
            end
            local ok_encode, encoded_arguments = pcall(freya.json.encode, call.arguments)
            if not ok_encode then
                encoded_arguments = JSON_NULL
            end
            normalized_calls[index] = {
                id = call_id,
                name = name,
                name_valid = type(call.name) == "string"
                    and #call.name > 0
                    and #call.name <= MAX_TOOL_NAME_BYTES,
                arguments = call.arguments,
                arguments_preview = truncate_utf8(encoded_arguments, 1024),
            }
        end
        local observe_payload = {
            turn = turn,
            model = response.model,
            text_preview = truncate_utf8(response.text, 4096),
            finish = response.finish,
            tool_call_count = #normalized_calls,
        }
        report, hook_error = invoke_hook(state, AFTER_MODEL_HOOK, "observe", observe_payload)
        if hook_error ~= nil then
            return make_result(state, hook_error.stop_reason, false, state.last_text, hook_error.error)
        end
        local calls_summary = {}
        for index, call in ipairs(normalized_calls) do
            calls_summary[index] = {
                id = call.id,
                name = truncate_utf8(call.name, MAX_TOOL_NAME_BYTES),
                arguments = call.arguments_preview,
            }
        end
        local assistant_message = {
            role = "assistant",
            text = response.text,
        }
        if #calls_summary > 0 then
            assistant_message.tool_calls = calls_summary
        end
        append_error = append_message(state, assistant_message)
        if append_error ~= nil then
            return append_error
        end
        if #normalized_calls == 0 then
            return make_result(state, "completed", true, response.text, nil)
        end
        if state.tool_calls + #normalized_calls > state.policy.max_tool_calls then
            return limit_result(
                state,
                "max_tool_calls",
                "LOOP_MAX_TOOL_CALLS",
                "the loop reached the configured tool call limit of " .. tostring(state.policy.max_tool_calls)
            )
        end
        for _, call in ipairs(normalized_calls) do
            state.tool_calls = state.tool_calls + 1
            local tool_error = run_tool_call(state, turn, call)
            if tool_error ~= nil then
                if tool_error.ok ~= nil then
                    return tool_error
                end
                return make_result(state, tool_error.stop_reason, false, state.last_text, tool_error.error)
            end
        end
    end
end

M.truncate_utf8 = truncate_utf8
M.extract_code = extract_code
M.BEFORE_MODEL_HOOK = BEFORE_MODEL_HOOK
M.AFTER_MODEL_HOOK = AFTER_MODEL_HOOK
M.BEFORE_TOOL_HOOK = BEFORE_TOOL_HOOK
M.AFTER_TOOL_HOOK = AFTER_TOOL_HOOK

return M
