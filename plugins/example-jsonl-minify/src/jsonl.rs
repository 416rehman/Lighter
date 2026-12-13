use crate::exports::lighter::plugin::codec::{
    BoolParam, CodecError, ConfigEntry, ConfigValue, Guest, Output, ParamDef, ParamKind, PluginInfo,
};
use crate::lighter::plugin::host;
use crate::minify::{self, Options};

pub struct JsonlPlugin;

impl Guest for JsonlPlugin {
    fn info() -> PluginInfo {
        PluginInfo {
            id: "jsonl".into(),
            group_id: "misc".into(),
            display_name: "JSONL".into(),
            extensions: vec!["jsonl".into(), "ndjson".into()],
            params: vec![ParamDef {
                key: "drop_empty_lines".into(),
                label: "Drop empty lines".into(),
                help: "Remove blank lines between records; JSON Lines readers skip them anyway".into(),
                kind: ParamKind::Bool(BoolParam { default: true }),
            }],
        }
    }

    fn sniff(header: Vec<u8>) -> u8 {
        minify::sniff(header)
    }

    fn compress(mut input: Vec<u8>, _file_name: String, config: Vec<ConfigEntry>) -> Result<Output, CodecError> {
        let drop_empty_lines = config
            .iter()
            .find(|entry| entry.key == "drop_empty_lines")
            .is_none_or(|entry| matches!(entry.value, ConfigValue::Bool(true)));
        let stats = minify::minify(&mut input, Options { drop_empty_lines }, host::progress)
            .map_err(|e| CodecError::Corrupt(format!("not valid JSON Lines: {e}")))?;
        Ok(Output { data: input, extension: String::new(), notes: stats.notes() })
    }
}
