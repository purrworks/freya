-- The built-in Freya Automation reference app.
--
-- The app package owns only its UI views/actions, bounded form and job-history
-- state, app commands and deterministic job work in `host/lib/automation.lua`
-- and `host/lib/operations.lua`. It declares no private plugin dependency and
-- uses only generic host primitives (`freya.ui`, `freya.jobs`, `freya.async`
-- and `freya.app`).

local automation = require("host.lib.automation")

automation.register()
