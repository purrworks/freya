//! Separation of broker-mediated Lua tools from direct purr-kit bindings.

use purr_kit::tool::CapabilitySlot;

const NO_DIRECT_BINDING_SLOTS: &[CapabilitySlot] = &[];

/// How one purr-kit tool invocation obtains authority.
///
/// Freya keeps two tool paths distinct and never mixes them for one tool:
///
/// - Source-listed Lua app tools declare no purr-kit `needs` and receive no
///   direct [`Binding`](purr_kit::tool::Binding). The guarded tool dispatcher
///   checks each call through the
///   [`HostCapabilityBroker`](crate::HostCapabilityBroker) against the
///   original caller's effective grants, such as
///   [`CapabilityRequest::ToolCall`](crate::CapabilityRequest::ToolCall), plus
///   the tool's own policy, and calls the purr-kit registry with an empty
///   capability set.
/// - Explicitly trusted local tools may receive a direct purr-kit `Binding`,
///   narrowed to the static [`CapabilitySlot`] whitelist recorded for that
///   tool. Their authority is that static whitelist, not a broker capability
///   request.
///
/// A tool is registered under exactly one path. A broker-mediated Lua tool
/// must not be handed a direct binding, and a direct-binding tool's whitelist
/// is static registration data that is never derived from manifest requests
/// or a [`CallContext`](freya_lua_host::CallContext).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolCapabilityPath {
    /// A source-listed Lua app tool authorized by broker-mediated checks.
    BrokerMediated,
    /// An explicitly trusted local tool using a static direct-binding
    /// whitelist.
    DirectBinding(&'static [CapabilitySlot]),
}

impl ToolCapabilityPath {
    /// Returns whether this is a broker-mediated source-listed Lua tool.
    pub const fn is_broker_mediated(self) -> bool {
        matches!(self, Self::BrokerMediated)
    }

    /// Returns the static direct-binding whitelist.
    ///
    /// A broker-mediated tool has no direct-binding slots and must never be
    /// handed a direct purr-kit binding.
    pub const fn direct_binding_slots(self) -> &'static [CapabilitySlot] {
        match self {
            Self::BrokerMediated => NO_DIRECT_BINDING_SLOTS,
            Self::DirectBinding(slots) => slots,
        }
    }
}
