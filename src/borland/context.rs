use crate::index::Source;
use serde_json::Value;
use std::collections::HashMap;

pub(super) fn forced_includes(files: &[Source], options: &Value) -> HashMap<usize, usize> {
    let Some(includes) = options["forcedIncludes"].as_object() else {
        return HashMap::new();
    };
    let find = |name: &str| files.iter().position(|f| f.name.eq_ignore_ascii_case(name));
    includes
        .iter()
        .filter_map(|(file, header)| Some((find(file)?, find(header.as_str()?)?)))
        .collect()
}
