-- The built-in Freya subagent orchestration plugin.
--
-- The package contributes one service, `freya.subagent`, whose closed
-- operation table is implemented in `host/lib/subagent.lua` over the
-- `freya.default_loop` service and the generic `freya.jobs` primitive. All
-- subagent orchestration, tracking and validation policy lives in this Lua
-- package; the runtime contains no subagent concept.

local subagent = require("host.lib.subagent")

subagent.register()
