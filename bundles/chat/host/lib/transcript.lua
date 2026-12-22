-- Bounded Chat transcript, history and UI-tree projection.
--
-- This module is package-local app policy. It owns the transcript bounds,
-- deterministic UI node keys, accessibility labels, loop-result mapping and
-- bounded model history context. It never talks to the host, model, tools or
-- another realm; the Chat app boundary lives in `host/lib/chat.lua`.

local M = {}

M.MAX_TRANSCRIPT_ENTRIES = 32
M.MAX_ENTRY_BYTES = 4096
M.MAX_TRANSCRIPT_BYTES = 32768
M.MAX_HISTORY_CONTEXT_BYTES = 4096
M.MAX_HISTORY_ENTRY_BYTES = 512

local ROLE_LABELS = {
    user = "User message",
    assistant = "Assistant message",
    tool = "Tool result",
    status = "Status entry",
}

local ROLE_PREFIXES = {
    user = "You: ",
    assistant = "Assistant: ",
    tool = "Tool: ",
    status = "Status: ",
}

local ROLE_TONES = {
    user = "neutral",
    assistant = "neutral",
    tool = "muted",
    status = "muted",
}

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

function M.new_store()
    return {
        entries = {},
        next_seq = 1,
        total_bytes = 0,
        trimmed = 0,
    }
end

function M.count(store)
    return #store.entries
end

function M.clear(store)
    store.entries = {}
    store.total_bytes = 0
    store.trimmed = 0
end

function M.snapshot(store)
    local entries = {}
    for index, entry in ipairs(store.entries) do
        entries[index] = {
            seq = entry.seq,
            role = entry.role,
            text = entry.text,
        }
    end
    return entries
end

local function append(store, role, text)
    if ROLE_LABELS[role] == nil then
        role = "status"
    end
    if type(text) ~= "string" then
        text = tostring(text)
    end
    local normalized = M.truncate_utf8(text, M.MAX_ENTRY_BYTES)
    local entry = {
        seq = store.next_seq,
        role = role,
        text = normalized,
    }
    store.next_seq = store.next_seq + 1
    store.entries[#store.entries + 1] = entry
    store.total_bytes = store.total_bytes + #normalized + #role + 16
    while #store.entries > M.MAX_TRANSCRIPT_ENTRIES
        or (store.total_bytes > M.MAX_TRANSCRIPT_BYTES and #store.entries > 1)
    do
        local removed = table.remove(store.entries, 1)
        if removed ~= nil then
            store.total_bytes = math.max(0, store.total_bytes - (#removed.text + #removed.role + 16))
            store.trimmed = store.trimmed + 1
        end
    end
    return entry
end

function M.append_user(store, text)
    return append(store, "user", text)
end

-- Maps one bounded default-loop result into transcript entries.
--
-- `user` messages (including consumed steer input) and, for non-cancelled
-- results, non-empty `assistant` text and `tool` results are appended in the
-- loop's message order. A cancelled turn appends only user messages so a
-- cancelled or late model result can never appear as a false assistant answer.
function M.apply_loop_result(store, result, original_input)
    local stop_reason = "error"
    if type(result) == "table" and type(result.stop_reason) == "string" then
        stop_reason = result.stop_reason
    end
    local messages = {}
    if type(result) == "table" and type(result.messages) == "table" then
        messages = result.messages
    end
    local cancelled = stop_reason == "cancelled"
    local appended_user = false
    local appended = 0
    for _, message in ipairs(messages) do
        if type(message) == "table" then
            local role = message.role
            if role == "user" then
                local text = message.text
                if type(text) == "string" and #text > 0 then
                    append(store, "user", text)
                    appended = appended + 1
                    appended_user = true
                end
            elseif not cancelled and role == "assistant" then
                local text = message.text
                if type(text) == "string" and #text > 0 then
                    append(store, "assistant", text)
                    appended = appended + 1
                end
            elseif not cancelled and role == "tool" then
                local name = message.name
                if type(name) ~= "string" or #name == 0 then
                    name = "tool"
                end
                local content = message.content
                if type(content) ~= "string" then
                    content = ""
                end
                append(store, "tool", name .. ": " .. content)
                appended = appended + 1
            end
        end
    end
    if not appended_user and type(original_input) == "string" and #original_input > 0 then
        append(store, "user", original_input)
        appended = appended + 1
    end
    return appended
end

-- Returns bounded recent user/assistant history for the next model request.
--
-- The newest entries are included first until the byte budget is spent, then
-- restored to chronological order. Tool results and status entries stay out
-- of the prompt history; they remain visible in the transcript.
function M.history_context(store)
    if #store.entries == 0 then
        return nil
    end
    local newest_first = {}
    local used = 0
    for index = #store.entries, 1, -1 do
        local entry = store.entries[index]
        if entry.role == "user" or entry.role == "assistant" then
            local text = M.truncate_utf8(entry.text, M.MAX_HISTORY_ENTRY_BYTES)
            local line = entry.role .. ": " .. text
            local cost = #line + 1
            if used + cost > M.MAX_HISTORY_CONTEXT_BYTES then
                break
            end
            newest_first[#newest_first + 1] = line
            used = used + cost
        end
    end
    if #newest_first == 0 then
        return nil
    end
    local ordered = {}
    for index = #newest_first, 1, -1 do
        ordered[#ordered + 1] = newest_first[index]
    end
    return table.concat(ordered, "\n")
end

local function status_tone(kind)
    if kind == "error" then
        return "danger"
    elseif kind == "cancelled" then
        return "warning"
    elseif kind == "completed" then
        return "success"
    elseif kind == "pending" then
        return "accent"
    end
    return "muted"
end

-- Renders the read-only bounded `ui/v1` Chat view tree for `state`.
--
-- Every node carries a deterministic key in the `ui/v1` tree; entry keys use
-- the monotonic transcript sequence so identical app state always renders an
-- identical tree. The transcript is bounded to 32 entries and 32 KiB, and the
-- view tree therefore stays far below the default `UiLimits`.
function M.render_tree(state)
    local transcript_children = {}
    local entries = state.transcript.entries
    if #entries == 0 then
        transcript_children[1] = {
            type = "text",
            key = "transcript-empty",
            text = "No messages yet. Type a message and send it, or run the chat command.",
            style = { tone = "muted" },
        }
    else
        for _, entry in ipairs(entries) do
            local prefix = ROLE_PREFIXES[entry.role] or ""
            local label = ROLE_LABELS[entry.role] or "Conversation entry"
            local tone = ROLE_TONES[entry.role] or "neutral"
            local base_key = "entry-" .. tostring(entry.seq)
            transcript_children[#transcript_children + 1] = {
                type = "panel",
                key = base_key,
                label = label,
                style = { gap = "small", padding = "small" },
                children = {
                    {
                        type = "text",
                        key = base_key .. "-text",
                        text = prefix .. entry.text,
                        style = { tone = tone },
                    },
                },
            }
        end
    end
    local pending_text = "Pending: none"
    local pending_tone = "muted"
    if state.pending then
        pending_text = "Pending: a chat turn is running"
        pending_tone = "accent"
    end
    return {
        type = "column",
        key = "chat-root",
        label = "Freya Chat",
        style = { gap = "medium", padding = "medium" },
        children = {
            {
                type = "scroll",
                key = "transcript-scroll",
                label = "Conversation transcript",
                style = { gap = "small", padding = "small" },
                children = transcript_children,
            },
            {
                type = "text",
                key = "chat-status",
                text = "Status: " .. state.status,
                style = { tone = status_tone(state.status_kind) },
            },
            {
                type = "text",
                key = "chat-pending",
                text = pending_text,
                style = { tone = pending_tone },
            },
            {
                type = "panel",
                key = "composer-panel",
                label = "Message composer",
                style = { gap = "small", padding = "small" },
                children = {
                    {
                        type = "text_input",
                        key = "composer-input",
                        label = "Message",
                        value = state.draft,
                        placeholder = "Type a message",
                        action = "compose",
                    },
                    {
                        type = "row",
                        key = "composer-actions",
                        label = "Chat actions",
                        style = { gap = "small" },
                        children = {
                            {
                                type = "button",
                                key = "send-button",
                                label = "Send",
                                action = "send",
                                draft_input = "composer-input",
                                style = { variant = "primary" },
                            },
                            {
                                type = "button",
                                key = "clear-button",
                                label = "Clear chat",
                                action = "clear",
                                style = { variant = "secondary" },
                            },
                        },
                    },
                },
            },
        },
    }
end

return M
