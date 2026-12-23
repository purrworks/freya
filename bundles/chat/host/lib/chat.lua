-- Built-in Freya Chat reference app policy and wiring.
--
-- Chat is app data and policy only: UI views and actions, bounded transcript
-- state, input validation, app commands and explicit model/approval policy.
-- The agent loop, prompt assembly, tool execution and approval mechanics stay
-- in the built-in `freya.default_loop` plugin, and the runtime provides only
-- generic host primitives.

local transcript = require("host.lib.transcript")

local M = {}

local VIEW_ID = "chat.main"
local LOOP_SERVICE = "freya.default_loop"

M.DEFAULT_MODEL = "scripted/freya.local"
M.DEFAULT_SYSTEM_PROMPT = "You are Freya Chat, a concise and helpful assistant."
M.MAX_MESSAGE_BYTES = 4096
M.MAX_SYSTEM_BYTES = 8192
M.MAX_MODEL_BYTES = 256
M.MAX_STATUS_BYTES = 512
M.MAX_PROMPT_CONTEXT_BYTES = 65536
M.MAX_COMBINED_SYSTEM_BYTES = 16384

local COMMAND_FIELDS = {
    message = true,
    input = true,
    model = true,
    system = true,
    policy = true,
    prompt_context = true,
    approval = true,
}

local state = {
    draft = "",
    transcript = transcript.new_store(),
    status = "Ready",
    status_kind = "idle",
    pending = false,
}

local function is_integer(value)
    return type(value) == "number"
        and value == math.floor(value)
        and value >= -9007199254740992
        and value <= 9007199254740992
end

local function is_whitespace_only(text)
    if text == "" then
        return true
    end
    return string.match(text, "%S") == nil
end

local function error_table(code, detail)
    return {
        code = transcript.truncate_utf8(tostring(code), 128),
        message = transcript.truncate_utf8(tostring(detail), 1024),
    }
end

local function set_status(text, kind)
    state.status = transcript.truncate_utf8(tostring(text), M.MAX_STATUS_BYTES)
    state.status_kind = kind
end

local function invalidate_view()
    freya.ui.invalidate(VIEW_ID)
end

local function fail_status(code, detail, invalidate)
    local error_info = error_table(code, detail)
    set_status("Error: " .. error_info.code .. ": " .. error_info.message, "error")
    if invalidate then
        invalidate_view()
    end
    return {
        ok = false,
        error = error_info,
        status = state.status,
    }
end

local function check_message(raw)
    if type(raw) ~= "string" then
        return nil, "CHAT_INVALID_REQUEST", "the chat message must be a string"
    end
    if is_whitespace_only(raw) then
        return nil, "CHAT_EMPTY_MESSAGE", "the chat message must not be empty"
    end
    if #raw > M.MAX_MESSAGE_BYTES then
        return nil,
            "CHAT_MESSAGE_TOO_LARGE",
            "the chat message must not exceed " .. tostring(M.MAX_MESSAGE_BYTES) .. " bytes"
    end
    return raw
end

local function validate_options(raw)
    local approval = raw.approval
    if approval ~= nil then
        if type(approval) ~= "string" then
            return nil, "CHAT_INVALID_REQUEST", "approval must be the string \"never\""
        end
        if approval ~= "never" then
            return nil,
                "CHAT_APPROVAL_UNSUPPORTED",
                "the Chat app supports only approval = \"never\"; non-never policies are rejected"
        end
    end
    local model = M.DEFAULT_MODEL
    if raw.model ~= nil then
        if type(raw.model) ~= "string" or #raw.model == 0 then
            return nil, "CHAT_INVALID_REQUEST", "model must be a non-empty string"
        end
        if #raw.model > M.MAX_MODEL_BYTES then
            return nil,
                "CHAT_MODEL_TOO_LARGE",
                "model must not exceed " .. tostring(M.MAX_MODEL_BYTES) .. " bytes"
        end
        model = raw.model
    end
    local system = M.DEFAULT_SYSTEM_PROMPT
    if raw.system ~= nil then
        if type(raw.system) ~= "string" then
            return nil, "CHAT_INVALID_REQUEST", "system must be a string"
        end
        if #raw.system > M.MAX_SYSTEM_BYTES then
            return nil,
                "CHAT_SYSTEM_TOO_LARGE",
                "system must not exceed " .. tostring(M.MAX_SYSTEM_BYTES) .. " bytes"
        end
        system = raw.system
    end
    if raw.policy ~= nil and type(raw.policy) ~= "table" then
        return nil, "CHAT_INVALID_REQUEST", "policy must be a table"
    end
    if raw.prompt_context ~= nil then
        if type(raw.prompt_context) ~= "table" then
            return nil, "CHAT_INVALID_REQUEST", "prompt_context must be a table"
        end
        local ok_encode, encoded = pcall(freya.json.encode, raw.prompt_context)
        if not ok_encode then
            return nil, "CHAT_INVALID_REQUEST", "prompt_context cannot be encoded: " .. tostring(encoded)
        end
        if #encoded > M.MAX_PROMPT_CONTEXT_BYTES then
            return nil,
                "CHAT_INVALID_REQUEST",
                "prompt_context must not exceed 65536 bytes"
        end
    end
    return {
        model = model,
        system = system,
        policy = raw.policy,
        prompt_context = raw.prompt_context,
    }
end

local function parse_command_input(input)
    if input == nil then
        local message, code, detail = check_message(state.draft)
        if message == nil then
            return nil, code, detail
        end
        local options, option_code, option_detail = validate_options({})
        if options == nil then
            return nil, option_code, option_detail
        end
        options.message = message
        options.consume_draft = true
        return options
    end
    if type(input) ~= "table" then
        return nil, "CHAT_INVALID_REQUEST", "chat input must be null or a table"
    end
    for key in pairs(input) do
        if type(key) ~= "string" or COMMAND_FIELDS[key] ~= true then
            return nil, "CHAT_INVALID_REQUEST", "chat input contains an unknown field"
        end
    end
    if input.message ~= nil and input.input ~= nil then
        return nil, "CHAT_INVALID_REQUEST", "chat input must not provide both message and input"
    end
    local raw = input.message
    if raw == nil then
        raw = input.input
    end
    if raw == nil then
        return nil, "CHAT_INVALID_REQUEST", "chat requires a message or input string"
    end
    local message, code, detail = check_message(raw)
    if message == nil then
        return nil, code, detail
    end
    local options, option_code, option_detail = validate_options(input)
    if options == nil then
        return nil, option_code, option_detail
    end
    options.message = message
    options.consume_draft = false
    return options
end

local function validate_empty_input(input, command)
    if input == nil then
        return true
    end
    if type(input) ~= "table" then
        return nil, "CHAT_INVALID_REQUEST", command .. " input must be null or an empty table"
    end
    for _ in pairs(input) do
        return nil, "CHAT_INVALID_REQUEST", command .. " input does not accept fields"
    end
    return true
end

local function is_cancellation_text(text)
    local code = string.match(text, "%[([A-Z][A-Z0-9_]*)%]")
    return code == "CANCELLED"
        or code == "LOOP_CANCELLED"
        or code == "REALM_CLOSED"
        or string.find(text, "CANCELLED", 1, true) ~= nil
end

local function build_request(message, options)
    local history = transcript.history_context(state.transcript)
    local system_parts = {}
    if options.system ~= "" then
        system_parts[#system_parts + 1] = options.system
    end
    if history ~= nil and history ~= "" then
        system_parts[#system_parts + 1] = "Conversation so far:\n" .. history
    end
    local system = table.concat(system_parts, "\n\n")
    if #system > M.MAX_COMBINED_SYSTEM_BYTES then
        system = transcript.truncate_utf8(system, M.MAX_COMBINED_SYSTEM_BYTES)
    end
    local request = {
        input = message,
        model = options.model,
        approval = "never",
    }
    if #system > 0 then
        request.system = system
    end
    if options.policy ~= nil then
        request.policy = options.policy
    end
    if options.prompt_context ~= nil then
        request.prompt_context = options.prompt_context
    else
        request.prompt_context = { input = message }
    end
    return request
end

local function read_error(value, fallback_code, fallback_message)
    local code = fallback_code
    local message = fallback_message
    if type(value) == "table" then
        if type(value.code) == "string" and #value.code > 0 then
            code = value.code
        end
        if type(value.message) == "string" and #value.message > 0 then
            message = value.message
        end
    end
    return error_table(code, message)
end

local function apply_loop_result(message, result)
    local stop_reason = "error"
    if type(result.stop_reason) == "string" then
        stop_reason = result.stop_reason
    end
    local ok_result = result.ok == true
    local cancelled = stop_reason == "cancelled"
    local error_info = nil
    if ok_result and stop_reason == "completed" then
        set_status("Completed", "completed")
    elseif cancelled then
        error_info = read_error(result.error, "LOOP_CANCELLED", "the chat turn was cancelled")
        set_status("Cancelled", "cancelled")
    else
        error_info = read_error(
            result.error,
            "LOOP_FAILED",
            "the default loop stopped with " .. stop_reason
        )
        set_status("Error: " .. error_info.code .. ": " .. error_info.message, "error")
    end
    local appended = transcript.apply_loop_result(state.transcript, result, message)
    local reply = {
        ok = ok_result and stop_reason == "completed",
        stop_reason = transcript.truncate_utf8(stop_reason, 64),
        status = state.status,
        transcript_count = transcript.count(state.transcript),
        appended = appended,
    }
    if type(result.text) == "string" and #result.text > 0 then
        reply.text = transcript.truncate_utf8(result.text, transcript.MAX_ENTRY_BYTES)
    end
    if type(result.model) == "string" and #result.model > 0 then
        reply.model = transcript.truncate_utf8(result.model, M.MAX_MODEL_BYTES)
    end
    if is_integer(result.turns) and result.turns >= 0 then
        reply.turns = result.turns
    end
    if is_integer(result.tool_calls) and result.tool_calls >= 0 then
        reply.tool_calls = result.tool_calls
    end
    if error_info ~= nil then
        reply.error = error_info
    end
    if cancelled then
        reply.cancelled = true
    end
    return reply
end

local function run_turn(message, options, consume_draft)
    local request = build_request(message, options)
    state.pending = true
    set_status("Waiting for model", "pending")
    local ok_call, reply = pcall(function()
        return freya.services.call(LOOP_SERVICE, { op = "run", request = request })
    end)
    state.pending = false
    if not ok_call then
        local text = tostring(reply)
        if is_cancellation_text(text) then
            if consume_draft then
                state.draft = ""
            end
            transcript.append_user(state.transcript, message)
            set_status("Cancelled", "cancelled")
            return {
                ok = false,
                stop_reason = "cancelled",
                cancelled = true,
                status = state.status,
                transcript_count = transcript.count(state.transcript),
                error = error_table("LOOP_CANCELLED", text),
            }
        end
        local error_info = error_table("CHAT_LOOP_FAILED", text)
        set_status("Error: " .. error_info.code .. ": " .. error_info.message, "error")
        return {
            ok = false,
            stop_reason = "error",
            status = state.status,
            transcript_count = transcript.count(state.transcript),
            error = error_info,
        }
    end
    if type(reply) ~= "table" then
        local error_info = error_table("CHAT_LOOP_FAILED", "the default loop returned a malformed service reply")
        set_status("Error: " .. error_info.code .. ": " .. error_info.message, "error")
        return {
            ok = false,
            stop_reason = "error",
            status = state.status,
            transcript_count = transcript.count(state.transcript),
            error = error_info,
        }
    end
    if reply.ok ~= true then
        local error_info = read_error(
            reply.error,
            "CHAT_LOOP_REJECTED",
            "the default loop rejected the chat request"
        )
        set_status("Error: " .. error_info.code .. ": " .. error_info.message, "error")
        return {
            ok = false,
            stop_reason = "rejected",
            status = state.status,
            transcript_count = transcript.count(state.transcript),
            error = error_info,
        }
    end
    local result = reply.result
    if type(result) ~= "table" then
        local error_info = error_table("CHAT_LOOP_FAILED", "the default loop returned a malformed result")
        set_status("Error: " .. error_info.code .. ": " .. error_info.message, "error")
        return {
            ok = false,
            stop_reason = "error",
            status = state.status,
            transcript_count = transcript.count(state.transcript),
            error = error_info,
        }
    end
    if consume_draft then
        state.draft = ""
    end
    return apply_loop_result(message, result)
end

local function handle_compose_action(arguments)
    if type(arguments) ~= "table" then
        return fail_status("CHAT_INVALID_REQUEST", "compose expects a value string", false)
    end
    for key in pairs(arguments) do
        if key ~= "value" then
            return fail_status("CHAT_INVALID_REQUEST", "compose contains an unknown field", false)
        end
    end
    local value = arguments.value
    if type(value) ~= "string" then
        return fail_status("CHAT_INVALID_REQUEST", "compose expects a value string", false)
    end
    if #value > M.MAX_MESSAGE_BYTES then
        return fail_status(
            "CHAT_MESSAGE_TOO_LARGE",
            "the composed message must not exceed " .. tostring(M.MAX_MESSAGE_BYTES) .. " bytes",
            false
        )
    end
    state.draft = value
    set_status("Ready", "idle")
    return {
        ok = true,
        draft_bytes = #value,
        status = state.status,
    }
end

local function extract_send_message(arguments)
    if arguments == nil then
        return state.draft, true, nil, nil, false
    end
    if type(arguments) ~= "table" then
        return nil, false, "CHAT_INVALID_REQUEST", "send expects a table or null", false
    end
    for key in pairs(arguments) do
        if key ~= "value" and key ~= "message" then
            return nil, false, "CHAT_INVALID_REQUEST", "send contains an unknown field", false
        end
    end
    if arguments.value ~= nil and arguments.message ~= nil then
        return nil, false, "CHAT_INVALID_REQUEST", "send must not provide both value and message", false
    end
    local raw = arguments.message
    local from_value = false
    if raw == nil then
        raw = arguments.value
        from_value = arguments.value ~= nil
    end
    if raw == nil then
        return state.draft, true, nil, nil, false
    end
    if type(raw) ~= "string" then
        return nil, false, "CHAT_INVALID_REQUEST", "the chat message must be a string", false
    end
    -- A declared draft-input button sends the current controlled draft as
    -- `value`; the accepted turn consumes it and any rejection keeps it.
    return raw, from_value, nil, nil, from_value
end

local function handle_send_action(arguments)
    local raw, consume_draft, code, detail, from_value = extract_send_message(arguments)
    if raw == nil then
        return fail_status(code, detail, false)
    end
    if from_value then
        state.draft = raw
    end
    local message, message_code, message_detail = check_message(raw)
    if message == nil then
        return fail_status(message_code, message_detail, false)
    end
    local options, option_code, option_detail = validate_options({})
    if options == nil then
        return fail_status(option_code, option_detail, false)
    end
    return run_turn(message, options, consume_draft)
end

local function clear_state()
    state.draft = ""
    transcript.clear(state.transcript)
    state.pending = false
    set_status("Ready", "idle")
end

local function handle_clear_action(arguments)
    local valid, code, detail = validate_empty_input(arguments, "clear")
    if not valid then
        return fail_status(code, detail, false)
    end
    clear_state()
    return {
        ok = true,
        status = state.status,
        transcript_count = 0,
    }
end

local function handle_chat_command(input)
    local parsed, code, detail = parse_command_input(input)
    if parsed == nil then
        return fail_status(code, detail, true)
    end
    -- Mark the view dirty before the turn starts: the realm owner thread is
    -- busy until the command callback returns, so the queued render observes
    -- the final state even when run cancellation rejects the trailing
    -- invalidation call on the cancelled run context.
    invalidate_view()
    local reply = run_turn(parsed.message, parsed, parsed.consume_draft)
    pcall(invalidate_view)
    return reply
end

local function handle_clear_command(input)
    local valid, code, detail = validate_empty_input(input, "clear")
    if not valid then
        return fail_status(code, detail, true)
    end
    clear_state()
    invalidate_view()
    return {
        ok = true,
        cleared = true,
        status = state.status,
        transcript_count = 0,
    }
end

local function handle_history_command(input)
    local valid, code, detail = validate_empty_input(input, "history")
    if not valid then
        return fail_status(code, detail, true)
    end
    local entries = transcript.snapshot(state.transcript)
    return {
        ok = true,
        entries = entries,
        count = #entries,
        trimmed = state.transcript.trimmed,
        status = state.status,
        status_kind = state.status_kind,
        draft = state.draft,
    }
end

function M.register()
    state.draft = ""
    state.transcript = transcript.new_store()
    state.pending = false
    set_status("Ready", "idle")
    freya.ui.view(VIEW_ID, { slot = "main", title = "Chat" }, function()
        return transcript.render_tree(state)
    end)
    freya.ui.action(VIEW_ID, "compose", handle_compose_action)
    freya.ui.action(VIEW_ID, "send", handle_send_action)
    freya.ui.action(VIEW_ID, "clear", handle_clear_action)
    freya.app.command("chat", handle_chat_command)
    freya.app.command("clear", handle_clear_command)
    freya.app.command("history", handle_history_command)
end

return M
