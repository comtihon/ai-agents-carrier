use std::collections::BTreeMap;
use std::path::Path;

use carrier_core::{Error, Result};

/// Configuration variables by name.
pub type Vars = BTreeMap<String, String>;

/// The variables of `dotenv` (skipped when the file does not exist) and of the
/// process, which wins. A process variable that is not Unicode is left out.
pub fn environment(dotenv: &Path) -> Result<Vars> {
    let mut vars = Vars::new();
    if dotenv.is_file() {
        // The parse error quotes the line, which may hold a secret.
        let broken = |_| Error::Invalid(format!("{} is not a valid .env file", dotenv.display()));
        for item in dotenvy::from_path_iter(dotenv).map_err(broken)? {
            let (name, value) = item.map_err(broken)?;
            vars.insert(name, value);
        }
    }
    vars.extend(std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))));
    Ok(vars)
}
