-- Minimal conformance fixture: contributes one service callback.
freya.context.register_service("sample.service", function()
    return { ready = true }
end)
