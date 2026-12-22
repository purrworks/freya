-- Built-in Freya Automation reference app policy and wiring.
--
-- Automation is app data and policy only: a bounded form, a bounded in-memory
-- job-history table, deterministic operation selection, semantic UI views and
-- actions, and app commands. It uses only generic host primitives:
-- `freya.ui` for the semantic view, `freya.jobs` for bounded background work,
-- `freya.async` for the tracked wait task that reconciles a job when it
-- settles, and `freya.app` for commands. It declares no private plugin
-- dependency and contains no chat, persona or agent-transcript concept.

local operations = require("host.lib.operations")

local M = {}

local VIEW_ID = "automation.main"

M.MAX_INPUT_BYTES = 2048
M.MAX_JOBS = 16
M.MAX_PREVIEW_BYTES = 64
M.MAX_STATUS_BYTES = 512
M.MAX_DETAIL_BYTES = 512
M.MAX_LABEL_BYTES = 128
M.MAX_ERROR_MESSAGE_BYTES = 1024

local ACTIVE_STATES = {
    queued = true,
    running = true,
    cancelling = true,
}

local TERMINAL_STATES = {
    succeeded = true,
    failed = true,
    cancelled = true,
}

local COMMAND_FIELDS = {
    input = true,
    text = true,
    operation = true,
}

local state = {
    input = "",
    operation = operations.DEFAULT_OPERATION,
    hide_finished = false,
    selected_job = nil,
    entries = {},
    by_id = {},
    next_seq = 1,
    status = "Ready",
    status_kind = "idle",
}

local function is_whitespace_only(text)
    if text == "" then
        return true
    end
    return string.match(text, "%S") == nil
end

local function error_table(code, detail)
    return {
        code = operations.truncate_utf8(tostring(code), 128),
        message = operations.truncate_utf8(tostring(detail), M.MAX_ERROR_MESSAGE_BYTES),
    }
end

local function set_status(text, kind)
    state.status = operations.truncate_utf8(tostring(text), M.MAX_STATUS_BYTES)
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

local function extract_code(text, fallback)
    local code = string.match(text, "%[([A-Z][A-Z0-9_]*)%]")
    if code ~= nil then
        return code
    end
    return fallback
end

local function count_states()
    local active = 0
    local finished = 0
    for _, entry in ipairs(state.entries) do
        if ACTIVE_STATES[entry.state] then
            active = active + 1
        elseif TERMINAL_STATES[entry.state] then
            finished = finished + 1
        end
    end
    return active, finished
end

local function normalize_selection()
    if state.selected_job ~= nil and state.by_id[state.selected_job] == nil then
        state.selected_job = nil
    end
end

local function remove_entry_at(index)
    local removed = table.remove(state.entries, index)
    if removed ~= nil then
        state.by_id[removed.job_id] = nil
        if state.selected_job == removed.job_id then
            state.selected_job = nil
        end
    end
    return removed
end

local function check_input(raw)
    if type(raw) ~= "string" then
        return nil, "AUTOMATION_INVALID_REQUEST", "the task input must be a string"
    end
    if is_whitespace_only(raw) then
        return nil, "AUTOMATION_EMPTY_INPUT", "the task input must not be empty"
    end
    if #raw > M.MAX_INPUT_BYTES then
        return nil,
            "AUTOMATION_INPUT_TOO_LARGE",
            "the task input must not exceed " .. tostring(M.MAX_INPUT_BYTES) .. " bytes"
    end
    return raw
end

local function check_operation(raw)
    if type(raw) ~= "string" then
        return nil, "AUTOMATION_UNKNOWN_OPERATION", "the operation must be a string"
    end
    if not operations.is_operation(raw) then
        return nil,
            "AUTOMATION_UNKNOWN_OPERATION",
            "the operation must be checksum, words or pairs"
    end
    return raw
end

local function validate_empty_input(input, command)
    if input == nil then
        return true
    end
    if type(input) ~= "table" then
        return nil, "AUTOMATION_INVALID_REQUEST", command .. " input must be null or an empty table"
    end
    for _ in pairs(input) do
        return nil, "AUTOMATION_INVALID_REQUEST", command .. " input does not accept fields"
    end
    return true
end

local function has_only_fields(value, allowed)
    for key in pairs(value) do
        if type(key) ~= "string" or allowed[key] ~= true then
            return false
        end
    end
    return true
end

local function apply_record(entry, record)
    local job_state, detail = operations.summarize_record(record)
    entry.state = job_state
    entry.detail = operations.truncate_utf8(detail, M.MAX_DETAIL_BYTES)
end

-- Spawns one tracked realm task that suspends on the host job wait and
-- reconciles the app entry from the authoritative terminal record when the job
-- settles. The wait resumes only after the runtime commits the terminal state,
-- so a cancelled job can never display a late callback result. The handler
-- ignores entries that clear/eviction already dropped and always invalidates
-- the view on the owning realm owner thread, never on a presentation thread.
local function spawn_waiter(entry)
    local job_id = entry.job_id
    local ok_spawn, spawned = pcall(function()
        return freya.async.spawn(function()
            local ok_wait, record = pcall(function()
                return freya.jobs.wait(job_id)
            end)
            if state.by_id[job_id] ~= entry then
                return
            end
            if ok_wait then
                apply_record(entry, record)
            else
                local ok_status, current = pcall(function()
                    return freya.jobs.status(job_id)
                end)
                if state.by_id[job_id] ~= entry then
                    return
                end
                if ok_status then
                    apply_record(entry, current)
                else
                    local text = tostring(record)
                    if string.find(text, "JOB_CANCELLED", 1, true) ~= nil then
                        entry.state = "cancelled"
                        entry.detail = "Cancelled"
                    end
                end
            end
            pcall(invalidate_view)
        end)
    end)
    if not ok_spawn then
        return false
    end
    return spawned ~= nil
end

local function perform_submit(input_text, operation, consume_draft, invalidate_on_error)
    local text, text_code, text_detail = check_input(input_text)
    if text == nil then
        return fail_status(text_code, text_detail, invalidate_on_error)
    end
    local valid_operation, operation_code, operation_detail = check_operation(operation)
    if valid_operation == nil then
        return fail_status(operation_code, operation_detail, invalidate_on_error)
    end
    local evict_index = nil
    if #state.entries >= M.MAX_JOBS then
        for index, entry in ipairs(state.entries) do
            if TERMINAL_STATES[entry.state] then
                evict_index = index
                break
            end
        end
        if evict_index == nil then
            return fail_status(
                "AUTOMATION_HISTORY_FULL",
                "tracked automation job history is full of active jobs",
                invalidate_on_error
            )
        end
    end
    local preview = operations.single_line_preview(text, M.MAX_PREVIEW_BYTES)
    local label = operations.truncate_utf8("automation " .. valid_operation .. ": " .. preview, M.MAX_LABEL_BYTES)
    local run = function(work)
        local input = type(work) == "table" and work or {}
        local work_operation = type(input.operation) == "string" and input.operation or ""
        local work_text = type(input.text) == "string" and input.text or ""
        return operations.compute(work_operation, work_text)
    end
    local ok_submit, receipt = pcall(function()
        return freya.jobs.submit({
            label = label,
            input = { operation = valid_operation, text = text },
            run = run,
        })
    end)
    if not ok_submit then
        local detail = tostring(receipt)
        local code = extract_code(detail, "AUTOMATION_JOB_REJECTED")
        return fail_status(code, detail, invalidate_on_error)
    end
    if type(receipt) ~= "table" or type(receipt.job_id) ~= "string" or #receipt.job_id == 0 then
        return fail_status(
            "AUTOMATION_JOB_REJECTED",
            "the host job primitive returned a malformed receipt",
            invalidate_on_error
        )
    end
    local job_id = receipt.job_id
    if evict_index ~= nil then
        remove_entry_at(evict_index)
    end
    local sequence = state.next_seq
    state.next_seq = sequence + 1
    local key_suffix = string.match(job_id, "^job:(%d+)$") or tostring(sequence)
    local entry = {
        seq = sequence,
        job_id = job_id,
        key = "job-" .. key_suffix,
        operation = valid_operation,
        label = label,
        input_preview = preview,
        state = "queued",
        detail = "Queued",
    }
    state.entries[#state.entries + 1] = entry
    state.by_id[job_id] = entry
    state.selected_job = job_id
    if consume_draft then
        state.input = ""
    end
    local automatic_update = spawn_waiter(entry)
    local status_text = "Submitted " .. job_id
    if not automatic_update then
        status_text = status_text .. " (refresh to update)"
    end
    set_status(status_text, "pending")
    return {
        ok = true,
        job_id = job_id,
        label = label,
        operation = valid_operation,
        state = "queued",
        status = state.status,
    }
end

local function reconcile_entries()
    local dropped = 0
    local index = 1
    while index <= #state.entries do
        local entry = state.entries[index]
        local ok_status, record = pcall(function()
            return freya.jobs.status(entry.job_id)
        end)
        if ok_status then
            apply_record(entry, record)
            index = index + 1
        else
            local text = tostring(record)
            local code = extract_code(text, "AUTOMATION_REFRESH_FAILED")
            if code == "JOB_REJECTED" or code == "JOB_NOT_FOUND" then
                remove_entry_at(index)
                dropped = dropped + 1
            else
                return nil, code, text
            end
        end
    end
    normalize_selection()
    return dropped
end

local function cancel_job_by_id(job_id, invalidate_on_error)
    if job_id == nil then
        return fail_status("AUTOMATION_NO_JOB_SELECTED", "select a tracked job before cancelling", invalidate_on_error)
    end
    if type(job_id) ~= "string" or #job_id == 0 then
        return fail_status("AUTOMATION_INVALID_REQUEST", "job_id must be a non-empty string", invalidate_on_error)
    end
    local entry = state.by_id[job_id]
    if entry == nil then
        return fail_status(
            "AUTOMATION_UNKNOWN_JOB",
            "the job is not tracked by this Automation instance",
            invalidate_on_error
        )
    end
    local ok_cancel, cancelled = pcall(function()
        return freya.jobs.cancel(job_id)
    end)
    if not ok_cancel then
        local detail = tostring(cancelled)
        local code = extract_code(detail, "AUTOMATION_CANCEL_FAILED")
        return fail_status(code, detail, invalidate_on_error)
    end
    local ok_status, record = pcall(function()
        return freya.jobs.status(job_id)
    end)
    if ok_status then
        apply_record(entry, record)
    elseif cancelled == true then
        if entry.state == "queued" then
            entry.state = "cancelled"
            entry.detail = "Cancelled"
        elseif entry.state == "running" then
            entry.state = "cancelling"
            entry.detail = "Cancelling"
        end
    end
    local accepted = cancelled == true
    if accepted then
        if entry.state == "cancelled" then
            set_status("Cancelled " .. job_id, "warning")
        else
            set_status("Cancel requested for " .. job_id, "warning")
        end
    elseif TERMINAL_STATES[entry.state] then
        set_status("Job " .. job_id .. " is already " .. entry.state, "idle")
    else
        set_status("Cancel request for " .. job_id .. " was not accepted", "warning")
    end
    return {
        ok = true,
        cancelled = accepted,
        job_id = job_id,
        state = entry.state,
        status = state.status,
    }
end

local function refresh_all(invalidate_on_error)
    local dropped, code, detail = reconcile_entries()
    if dropped == nil then
        return fail_status(code, detail, invalidate_on_error)
    end
    local active, finished = count_states()
    local count = #state.entries
    local noun = " jobs"
    if count == 1 then
        noun = " job"
    end
    set_status("Refreshed " .. tostring(count) .. noun, "idle")
    return {
        ok = true,
        count = count,
        active = active,
        finished = finished,
        dropped = dropped,
        status = state.status,
    }
end

local function clear_all()
    local cancelled = 0
    local active_ids = {}
    for _, entry in ipairs(state.entries) do
        if ACTIVE_STATES[entry.state] then
            active_ids[#active_ids + 1] = entry.job_id
        end
    end
    for _, job_id in ipairs(active_ids) do
        local ok_cancel, was_cancelled = pcall(function()
            return freya.jobs.cancel(job_id)
        end)
        if ok_cancel and was_cancelled == true then
            cancelled = cancelled + 1
        end
    end
    state.entries = {}
    state.by_id = {}
    state.selected_job = nil
    state.input = ""
    state.operation = operations.DEFAULT_OPERATION
    state.hide_finished = false
    set_status("Ready", "idle")
    return cancelled
end

local function snapshot_list()
    local entries = {}
    for index, entry in ipairs(state.entries) do
        entries[index] = {
            job_id = entry.job_id,
            operation = entry.operation,
            label = entry.label,
            input_preview = entry.input_preview,
            state = entry.state,
            detail = entry.detail,
        }
    end
    local active, finished = count_states()
    return {
        ok = true,
        entries = entries,
        count = #entries,
        active = active,
        finished = finished,
        selected_job = state.selected_job,
        input = state.input,
        operation = state.operation,
        hide_finished = state.hide_finished,
        status = state.status,
        status_kind = state.status_kind,
    }
end

local function handle_compose_action(arguments)
    if type(arguments) ~= "table" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "compose expects a value string", false)
    end
    if not has_only_fields(arguments, { value = true }) then
        return fail_status("AUTOMATION_INVALID_REQUEST", "compose contains an unknown field", false)
    end
    local value = arguments.value
    if type(value) ~= "string" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "compose expects a value string", false)
    end
    if #value > M.MAX_INPUT_BYTES then
        return fail_status(
            "AUTOMATION_INPUT_TOO_LARGE",
            "the task input must not exceed " .. tostring(M.MAX_INPUT_BYTES) .. " bytes",
            false
        )
    end
    state.input = value
    set_status("Ready", "idle")
    return {
        ok = true,
        input_bytes = #value,
        status = state.status,
    }
end

local function handle_select_operation_action(arguments)
    if type(arguments) ~= "table" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "select_operation expects a selected string", false)
    end
    if not has_only_fields(arguments, { selected = true }) then
        return fail_status("AUTOMATION_INVALID_REQUEST", "select_operation contains an unknown field", false)
    end
    local selected = arguments.selected
    if type(selected) ~= "string" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "select_operation expects a selected string", false)
    end
    local operation, code, detail = check_operation(selected)
    if operation == nil then
        return fail_status(code, detail, false)
    end
    state.operation = operation
    set_status("Ready", "idle")
    return {
        ok = true,
        operation = state.operation,
        status = state.status,
    }
end

local function handle_toggle_filter_action(arguments)
    if type(arguments) ~= "table" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "toggle_filter expects a checked boolean", false)
    end
    if not has_only_fields(arguments, { checked = true }) then
        return fail_status("AUTOMATION_INVALID_REQUEST", "toggle_filter contains an unknown field", false)
    end
    if type(arguments.checked) ~= "boolean" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "toggle_filter expects a checked boolean", false)
    end
    state.hide_finished = arguments.checked
    set_status("Ready", "idle")
    return {
        ok = true,
        hide_finished = state.hide_finished,
        status = state.status,
    }
end

local function handle_select_job_action(arguments)
    if type(arguments) ~= "table" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "select_job expects a selected string", false)
    end
    if not has_only_fields(arguments, { selected = true }) then
        return fail_status("AUTOMATION_INVALID_REQUEST", "select_job contains an unknown field", false)
    end
    local selected = arguments.selected
    if type(selected) ~= "string" or state.by_id[selected] == nil then
        return fail_status("AUTOMATION_UNKNOWN_JOB", "the selected job is not tracked by this instance", false)
    end
    state.selected_job = selected
    set_status("Ready", "idle")
    return {
        ok = true,
        selected_job = selected,
        status = state.status,
    }
end

local function handle_submit_action(arguments)
    if arguments == nil then
        return perform_submit(state.input, state.operation, true, false)
    end
    if type(arguments) ~= "table" then
        return fail_status("AUTOMATION_INVALID_REQUEST", "submit expects null or a table", false)
    end
    if arguments.value ~= nil then
        if not has_only_fields(arguments, { value = true }) then
            return fail_status("AUTOMATION_INVALID_REQUEST", "submit contains an unknown field", false)
        end
        local raw = arguments.value
        if type(raw) ~= "string" then
            return fail_status("AUTOMATION_INVALID_REQUEST", "submit expects a value string", false)
        end
        -- A declared draft-input button sends the current controlled draft as
        -- `value`; preserve it on rejection and consume it when accepted.
        state.input = raw
        return perform_submit(raw, state.operation, true, false)
    end
    if not has_only_fields(arguments, {}) then
        return fail_status("AUTOMATION_INVALID_REQUEST", "submit contains an unknown field", false)
    end
    return perform_submit(state.input, state.operation, true, false)
end

local function handle_cancel_action(arguments)
    local valid, code, detail = validate_empty_input(arguments, "cancel")
    if not valid then
        return fail_status(code, detail, false)
    end
    return cancel_job_by_id(state.selected_job, false)
end

local function handle_refresh_action(arguments)
    local valid, code, detail = validate_empty_input(arguments, "refresh")
    if not valid then
        return fail_status(code, detail, false)
    end
    return refresh_all(false)
end

local function handle_clear_action(arguments)
    local valid, code, detail = validate_empty_input(arguments, "clear")
    if not valid then
        return fail_status(code, detail, false)
    end
    local cancelled = clear_all()
    return {
        ok = true,
        cleared = true,
        cancelled = cancelled,
        status = state.status,
        job_count = 0,
    }
end

local function parse_submit_command(input)
    if input == nil then
        local text, text_code, text_detail = check_input(state.input)
        if text == nil then
            return nil, text_code, text_detail
        end
        local operation, operation_code, operation_detail = check_operation(state.operation)
        if operation == nil then
            return nil, operation_code, operation_detail
        end
        return {
            text = text,
            operation = operation,
            consume_draft = true,
        }
    end
    if type(input) ~= "table" then
        return nil, "AUTOMATION_INVALID_REQUEST", "submit input must be null or a table"
    end
    if not has_only_fields(input, COMMAND_FIELDS) then
        return nil, "AUTOMATION_INVALID_REQUEST", "submit input contains an unknown field"
    end
    if input.input ~= nil and input.text ~= nil then
        return nil, "AUTOMATION_INVALID_REQUEST", "submit input must not provide both input and text"
    end
    local raw = input.input
    if raw == nil then
        raw = input.text
    end
    if raw == nil then
        return nil, "AUTOMATION_INVALID_REQUEST", "submit requires an input or text string"
    end
    local text, text_code, text_detail = check_input(raw)
    if text == nil then
        return nil, text_code, text_detail
    end
    local raw_operation = state.operation
    if input.operation ~= nil then
        raw_operation = input.operation
    end
    local operation, operation_code, operation_detail = check_operation(raw_operation)
    if operation == nil then
        return nil, operation_code, operation_detail
    end
    return {
        text = text,
        operation = operation,
        consume_draft = false,
    }
end

local function finish_command(reply)
    -- The view is marked dirty before the command returns; a cancelled trailing
    -- invalidation never turns an already-applied result into a failed command.
    pcall(invalidate_view)
    return reply
end

local function handle_submit_command(input)
    local parsed, code, detail = parse_submit_command(input)
    if parsed == nil then
        return finish_command(fail_status(code, detail, false))
    end
    return finish_command(perform_submit(parsed.text, parsed.operation, parsed.consume_draft, false))
end

local function handle_cancel_command(input)
    local target = nil
    if input == nil then
        target = state.selected_job
    elseif type(input) ~= "table" then
        return finish_command(
            fail_status("AUTOMATION_INVALID_REQUEST", "cancel input must be null or a table", false)
        )
    else
        if not has_only_fields(input, { job_id = true }) then
            return finish_command(
                fail_status("AUTOMATION_INVALID_REQUEST", "cancel input contains an unknown field", false)
            )
        end
        if input.job_id == nil then
            return finish_command(
                fail_status("AUTOMATION_INVALID_REQUEST", "cancel requires a job_id string", false)
            )
        end
        target = input.job_id
    end
    return finish_command(cancel_job_by_id(target, false))
end

local function handle_refresh_command(input)
    local valid, code, detail = validate_empty_input(input, "refresh")
    if not valid then
        return finish_command(fail_status(code, detail, false))
    end
    return finish_command(refresh_all(false))
end

local function handle_list_command(input)
    local valid, code, detail = validate_empty_input(input, "list")
    if not valid then
        return finish_command(fail_status(code, detail, false))
    end
    normalize_selection()
    return snapshot_list()
end

local function handle_clear_command(input)
    local valid, code, detail = validate_empty_input(input, "clear")
    if not valid then
        return finish_command(fail_status(code, detail, false))
    end
    local cancelled = clear_all()
    return finish_command({
        ok = true,
        cleared = true,
        cancelled = cancelled,
        status = state.status,
        job_count = 0,
    })
end

local function status_tone(kind)
    if kind == "error" then
        return "danger"
    elseif kind == "pending" then
        return "accent"
    elseif kind == "success" then
        return "success"
    elseif kind == "warning" then
        return "warning"
    end
    return "muted"
end

local function job_state_tone(job_state)
    if job_state == "failed" then
        return "danger"
    elseif job_state == "succeeded" then
        return "success"
    elseif job_state == "cancelled" then
        return "warning"
    end
    return "accent"
end

local function detail_line(entry)
    if entry.state == "succeeded" then
        return "Result: " .. entry.detail
    elseif entry.state == "failed" then
        return "Error: " .. entry.detail
    end
    return "State: " .. entry.detail
end

local function detail_tone(entry)
    if entry.state == "failed" then
        return "danger"
    elseif entry.state == "succeeded" then
        return "success"
    elseif entry.state == "cancelled" or entry.state == "cancelling" then
        return "warning"
    end
    return "muted"
end

local function operation_options()
    local options = {}
    for index, option in ipairs(operations.OPERATIONS) do
        options[index] = {
            value = option.value,
            label = option.label,
        }
    end
    return options
end

local function job_options()
    local options = {}
    for index = #state.entries, 1, -1 do
        local entry = state.entries[index]
        options[#options + 1] = {
            value = entry.job_id,
            label = entry.job_id .. " " .. entry.operation .. " (" .. entry.state .. ")",
        }
    end
    return options
end

-- Renders the bounded `ui/v1` Automation view tree from current app state.
--
-- The tree uses deterministic keys (`job-<n>` derives from the host job id),
-- closed node types and closed style tokens only. Job entries are bounded to 16
-- records with bounded detail lines, so the tree stays far below default
-- `UiLimits` and contains no URL, remote asset, path or host object.
local function render_tree()
    local active, finished = count_states()
    local total = #state.entries
    local selected_job = state.selected_job
    if selected_job ~= nil and state.by_id[selected_job] == nil then
        selected_job = nil
    end
    local job_children = {}
    for index = #state.entries, 1, -1 do
        local entry = state.entries[index]
        local visible = true
        if state.hide_finished and not ACTIVE_STATES[entry.state] then
            visible = false
        end
        if visible then
            local key = entry.key
            job_children[#job_children + 1] = {
                type = "panel",
                key = key,
                label = "Job " .. entry.job_id,
                style = { gap = "small", padding = "small" },
                children = {
                    {
                        type = "text",
                        key = key .. "-header",
                        text = entry.job_id .. " | " .. entry.operation .. " | " .. entry.state,
                        style = { tone = job_state_tone(entry.state) },
                    },
                    {
                        type = "text",
                        key = key .. "-input",
                        text = "Input: " .. entry.input_preview,
                        style = { tone = "muted" },
                    },
                    {
                        type = "text",
                        key = key .. "-detail",
                        text = detail_line(entry),
                        style = { tone = detail_tone(entry) },
                    },
                },
            }
        end
    end
    if #job_children == 0 then
        local empty_text = "No jobs yet. Submit a job to run it in the background."
        if total > 0 then
            empty_text = "No active jobs match the current filter."
        end
        job_children[1] = {
            type = "text",
            key = "jobs-empty",
            text = empty_text,
            style = { tone = "muted" },
        }
    end
    local filter_text = "Showing all jobs"
    if state.hide_finished then
        filter_text = "Showing active jobs only"
    end
    return {
        type = "column",
        key = "automation-root",
        label = "Freya Automation",
        style = { gap = "medium", padding = "medium" },
        children = {
            {
                type = "panel",
                key = "request-panel",
                label = "Automation job request",
                style = { gap = "small", padding = "small" },
                children = {
                    {
                        type = "text_input",
                        key = "task-input",
                        label = "Task input",
                        value = state.input,
                        placeholder = "Enter text for the automation job",
                        action = "compose",
                    },
                    {
                        type = "row",
                        key = "request-options",
                        label = "Job options",
                        style = { gap = "small" },
                        children = {
                            {
                                type = "select",
                                key = "operation-select",
                                label = "Operation",
                                options = operation_options(),
                                selected = state.operation,
                                action = "select_operation",
                            },
                            {
                                type = "checkbox",
                                key = "hide-finished",
                                label = "Hide finished jobs",
                                checked = state.hide_finished,
                                action = "toggle_filter",
                            },
                        },
                    },
                    {
                        type = "row",
                        key = "request-actions",
                        label = "Job actions",
                        style = { gap = "small" },
                        children = {
                            {
                                type = "button",
                                key = "submit-button",
                                label = "Submit job",
                                action = "submit",
                                draft_input = "task-input",
                                style = { variant = "primary" },
                            },
                            {
                                type = "button",
                                key = "cancel-button",
                                label = "Cancel selected",
                                action = "cancel",
                                style = { variant = "secondary" },
                            },
                            {
                                type = "button",
                                key = "refresh-button",
                                label = "Refresh jobs",
                                action = "refresh",
                                style = { variant = "secondary" },
                            },
                            {
                                type = "button",
                                key = "clear-button",
                                label = "Clear jobs",
                                action = "clear",
                                style = { variant = "ghost" },
                            },
                        },
                    },
                },
            },
            {
                type = "text",
                key = "automation-status",
                text = "Status: " .. state.status,
                style = { tone = status_tone(state.status_kind) },
            },
            {
                type = "text",
                key = "automation-summary",
                text = "Jobs: "
                    .. tostring(total)
                    .. " tracked, "
                    .. tostring(active)
                    .. " active, "
                    .. tostring(finished)
                    .. " finished",
                style = { tone = "muted" },
            },
            {
                type = "text",
                key = "automation-filter",
                text = filter_text,
                style = { tone = "muted" },
            },
            {
                type = "panel",
                key = "history-panel",
                label = "Automation job history",
                style = { gap = "small", padding = "small" },
                children = {
                    {
                        type = "select",
                        key = "job-select",
                        label = "Selected job",
                        options = job_options(),
                        selected = selected_job,
                        action = "select_job",
                    },
                    {
                        type = "scroll",
                        key = "job-scroll",
                        label = "Automation job list",
                        style = { gap = "small", padding = "small" },
                        children = job_children,
                    },
                },
            },
        },
    }
end

function M.register()
    state.input = ""
    state.operation = operations.DEFAULT_OPERATION
    state.hide_finished = false
    state.selected_job = nil
    state.entries = {}
    state.by_id = {}
    state.next_seq = 1
    set_status("Ready", "idle")
    freya.ui.view(VIEW_ID, { slot = "main", title = "Automation" }, function()
        return render_tree()
    end)
    freya.ui.action(VIEW_ID, "compose", handle_compose_action)
    freya.ui.action(VIEW_ID, "select_operation", handle_select_operation_action)
    freya.ui.action(VIEW_ID, "toggle_filter", handle_toggle_filter_action)
    freya.ui.action(VIEW_ID, "select_job", handle_select_job_action)
    freya.ui.action(VIEW_ID, "submit", handle_submit_action)
    freya.ui.action(VIEW_ID, "cancel", handle_cancel_action)
    freya.ui.action(VIEW_ID, "refresh", handle_refresh_action)
    freya.ui.action(VIEW_ID, "clear", handle_clear_action)
    freya.app.command("submit", handle_submit_command)
    freya.app.command("cancel", handle_cancel_command)
    freya.app.command("refresh", handle_refresh_command)
    freya.app.command("list", handle_list_command)
    freya.app.command("clear", handle_clear_command)
end

return M
