use lighter_plugin_sdk::ParamDef;

/// Every parameter the system knows, grouped the way the UI shows them.
#[derive(Debug, Clone)]
pub struct SchemaDoc {
    /// Global Defaults → All.
    pub common: Vec<ParamDef>,
    pub groups: Vec<GroupSchema>,
    pub codecs: Vec<CodecSchema>,
}

#[derive(Debug, Clone)]
pub struct GroupSchema {
    pub id: &'static str,
    pub display_name: &'static str,
    pub params: Vec<ParamDef>,
}

#[derive(Debug, Clone)]
pub struct CodecSchema {
    pub id: &'static str,
    pub display_name: &'static str,
    pub group: &'static str,
    pub extensions: Vec<&'static str>,
    pub params: Vec<ParamDef>,
}

impl SchemaDoc {
    /// Every scoped parameter as `(scope, def)` where scope is a group or codec id. CLI flags are
    /// `--{scope}.{flag_key}`.
    pub fn scoped_params(&self) -> impl Iterator<Item = (&'static str, &ParamDef)> {
        let groups = self.groups.iter().flat_map(|g| g.params.iter().map(move |p| (g.id, p)));
        let codecs = self.codecs.iter().flat_map(|c| c.params.iter().map(move |p| (c.id, p)));
        groups.chain(codecs)
    }

    /// Look up a parameter by scope (`"all"`, group id or codec id) and key.
    pub fn find(&self, scope: &str, key: &str) -> Option<&ParamDef> {
        if scope == "all" {
            return self.common.iter().find(|p| p.key == key);
        }
        self.groups
            .iter()
            .find(|g| g.id == scope)
            .map(|g| &g.params)
            .or_else(|| self.codecs.iter().find(|c| c.id == scope).map(|c| &c.params))
            .and_then(|params| params.iter().find(|p| p.key == key))
    }
}
