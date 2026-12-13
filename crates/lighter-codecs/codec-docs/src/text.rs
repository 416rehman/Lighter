use std::io::Read;

use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, SNIFF_LEN, groups,
};

use crate::convert::{MAX_TEXT, text_limit, valid_text};
use crate::util::check_cancel;

/// Plain text is conversion-only. Never rewrite whitespace or normalize a user's source.
pub struct TextCodec;

// A UTF-8 code point may straddle a read. Return the number of bytes
// validated, leaving at most three bytes to prepend to the next block.
fn valid_prefix(bytes: &[u8]) -> Option<usize> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    valid_text(text).then_some(text.len())
}

impl CodecPlugin for TextCodec {
    fn id(&self) -> &'static str {
        "txt"
    }
    fn group_id(&self) -> &'static str {
        groups::DOCS
    }
    fn display_name(&self) -> &'static str {
        "TXT"
    }
    fn extensions(&self) -> &'static [&'static str] {
        &["txt"]
    }
    fn requires_extension(&self) -> bool {
        true
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        u8::from(
            !header.is_empty() && valid_prefix(header).is_some_and(|n| n == header.len() || header.len() == SNIFF_LEN),
        )
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn handles_target_size(&self) -> bool {
        true
    }
    fn compress(
        &self,
        input: &InputSource,
        _config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        check_cancel(sink)?;
        if input.extension() != "txt" {
            return Err(CodecError::Unsupported("Select a .txt file".into()));
        }
        if input.len() > MAX_TEXT as u64 {
            return Err(text_limit());
        }
        let invalid = || CodecError::Unsupported("Select a UTF-8 text file".into());
        let mut file = input.open()?;
        let mut chunk = [0; 16 * 1024];
        let mut tail = 0;
        let mut total = 0;
        loop {
            check_cancel(sink)?;
            let read = file.read(&mut chunk[tail..])?;
            if read == 0 {
                if total == 0 || tail != 0 {
                    return Err(invalid());
                }
                break;
            }
            total += read;
            if total > MAX_TEXT {
                return Err(text_limit());
            }
            let len = read + tail;
            let end = valid_prefix(&chunk[..len]).ok_or_else(invalid)?;
            tail = len - end;
            chunk.copy_within(end..len, 0);
        }
        Err(CodecError::AlreadyOptimal("Choose a format to convert this text document".into()))
    }
}
