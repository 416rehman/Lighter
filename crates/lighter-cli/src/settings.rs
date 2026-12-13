//! Settings flags → the session tier of the cascade: the run's flags override
//! Global Defaults for this batch only and never touch config.toml.

use anyhow::{Result, anyhow};
use clap::ArgMatches;
use lighter_core::cascade::{Scope, Target};
use lighter_core::session::Session;
use lighter_plugin_sdk::{ParamKind, ParamValue, common};
use lighter_registry::{Registry, SchemaDoc};

use crate::cli::{FlagScope, ParamFlag, param_flags};

/// One session override.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Override {
    pub scope: Scope,
    pub key: &'static str,
    pub value: ParamValue,
}

/// The overrides a command line asks for, least specific first (the cascade lets codec beat
/// group beat all, whatever order they are set in).
pub fn from_matches(matches: &ArgMatches, schema: &SchemaDoc, registry: &Registry) -> Result<Vec<Override>> {
    let mut out = Vec::new();
    let flags = param_flags(schema);
    let scope_of = |flag: &ParamFlag| -> Option<Scope> {
        match flag.scope {
            FlagScope::All => Some(Scope::All),
            FlagScope::Group(id) => registry.group_by_id(id).map(|g| Scope::Group(g.index)),
            FlagScope::Codec(id) => registry.codec_by_id(id).map(|c| Scope::Codec(c.index)),
        }
    };
    if matches.get_flag("overwrite") {
        out.push(Override { scope: Scope::All, key: common::OUTPUT.key, value: overwrite_value() });
    }
    if let Some(format) = matches.get_one::<String>("format") {
        out.extend(format_overrides(format, schema, registry)?);
    }
    for pass in [0, 1, 2] {
        for flag in &flags {
            let rank = match flag.scope {
                FlagScope::All => 0,
                FlagScope::Group(_) => 1,
                FlagScope::Codec(_) => 2,
            };
            if rank != pass {
                continue;
            }
            if let Some(value) = matches.get_one::<ParamValue>(&flag.long) {
                let scope = scope_of(flag).ok_or_else(|| anyhow!("--{} names an unknown group or codec", flag.long))?;
                out.push(Override { scope, key: flag.def.key, value: *value });
            }
        }
    }
    Ok(out)
}

fn overwrite_value() -> ParamValue {
    let index = common::OUTPUT.option_slugs().iter().position(|s| s == "overwrite").unwrap_or(1);
    ParamValue::Enum(index as u16)
}

/// `--format X`: every group and codec whose own `format` parameter offers X.
pub fn format_overrides(format: &str, schema: &SchemaDoc, registry: &Registry) -> Result<Vec<Override>> {
    let mut out = Vec::new();
    let option = |params: &[lighter_plugin_sdk::ParamDef]| {
        params
            .iter()
            .find(|d| matches!(d.key, "format" | "video_format") && matches!(d.kind, ParamKind::Enum { .. }))
            .and_then(|d| {
                d.option_slugs().iter().position(|s| s == format).map(|i| (d.key, ParamValue::Enum(i as u16)))
            })
    };
    for group in &schema.groups {
        if let (Some((key, value)), Some(info)) = (option(&group.params), registry.group_by_id(group.id)) {
            out.push(Override { scope: Scope::Group(info.index), key, value });
        }
    }
    for codec in &schema.codecs {
        if let (Some((key, value)), Some(info)) = (option(&codec.params), registry.codec_by_id(codec.id)) {
            out.push(Override { scope: Scope::Codec(info.index), key, value });
        }
    }
    if out.is_empty() {
        return Err(anyhow!("no file type can be converted to {format}"));
    }
    Ok(out)
}

/// Sets the overrides on a session before any file is added.
pub fn apply(session: &Session, overrides: &[Override]) -> Result<()> {
    for o in overrides {
        session
            .set_override(Target::Session(o.scope), o.key, o.value)
            .map_err(|e| anyhow!("cannot use the setting {}: {e}", o.key.replace('_', "-")))?;
    }
    Ok(())
}

/// The Aggressive intensity for every group (`--mode aggressive`).
pub fn aggressive() -> Override {
    let index = common::INTENSITY.option_slugs().iter().position(|s| s == "aggressive").unwrap_or(2);
    Override { scope: Scope::All, key: common::INTENSITY.key, value: ParamValue::Enum(index as u16) }
}
