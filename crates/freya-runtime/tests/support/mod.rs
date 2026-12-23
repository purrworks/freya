//! Shared dispatcher helper for Lua package integration tests.

pub fn expect_err<T, E>(result: Result<T, E>) -> E {
    match result {
        Ok(_) => panic!("expected an error, got a successful result"),
        Err(error) => error,
    }
}

pub struct TestDispatcher;

impl freya_lua_host::HostDispatcher for TestDispatcher {
    fn generate(
        &self,
        _request: freya_lua_host::HostLlmRequest,
        _context: &freya_lua_host::CallContext,
    ) -> Result<freya_lua_host::HostLlmResponse, freya_lua_host::LuaHostError> {
        Err(freya_lua_host::LuaHostError::new(
            freya_lua_host::LuaHostErrorCode::HostUnavailable,
            "this test dispatcher has no model provider",
        ))
    }

    fn invoke_tool(
        &self,
        _name: &str,
        _arguments: &freya_lua_host::HostValue,
        _context: &freya_lua_host::CallContext,
    ) -> Result<freya_lua_host::HostValue, freya_lua_host::LuaHostError> {
        Err(freya_lua_host::LuaHostError::new(
            freya_lua_host::LuaHostErrorCode::HostUnavailable,
            "this test dispatcher has no tool registry",
        ))
    }
}

pub fn test_dispatcher() -> std::sync::Arc<TestDispatcher> {
    std::sync::Arc::new(TestDispatcher)
}
