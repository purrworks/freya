-- Minimal conformance fixture: registers one command and loads a package-local module.
local greeting = require("lib.greeting")

freya.app.command("sample.greet", function()
    return { message = greeting.message }
end)
