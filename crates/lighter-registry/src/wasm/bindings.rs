//! Host bindings generated from `plugins/wit/lighter-plugin.wit`.

wasmtime::component::bindgen!({
    path: "../../plugins/wit/lighter-plugin.wit",
    world: "codec-plugin",
});

pub(crate) use exports::lighter::plugin::codec::{
    CodecError as GuestError, ConfigEntry, ConfigValue, Output, ParamDef as GuestParamDef, ParamKind as GuestParamKind,
    PluginInfo,
};
pub(crate) use lighter::plugin::host::Host;
