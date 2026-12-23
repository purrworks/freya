-- The built-in Freya Chat reference app.
--
-- The app package owns only its UI views/actions, bounded transcript state,
-- app commands and explicit model/system/approval policy in
-- `host/lib/chat.lua` and `host/lib/transcript.lua`. The default agent loop is
-- the private `freya.default_loop` plugin from `bundles/default-loop`, mounted
-- by the app manifest `inject` dependency.

local chat = require("host.lib.chat")

chat.register()
