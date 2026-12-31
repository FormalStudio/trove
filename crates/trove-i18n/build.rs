//! Turns `lang/*.toml` into sorted static tables, so the app parses nothing at run time.

use std::fmt::Write;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo::rerun-if-changed=lang");
    let mut out = String::new();
    for code in ["nl", "es", "de", "fr"] {
        let catalog: toml::Table = std::fs::read_to_string(format!("lang/{code}.toml"))?.parse()?;
        let mut single = Vec::new();
        let mut plural = Vec::new();
        for (key, value) in &catalog {
            match value {
                toml::Value::String(s) => single.push((key.as_str(), s.as_str())),
                toml::Value::Table(forms) => {
                    let form = |name: &str| {
                        forms.get(name).and_then(|v| v.as_str()).ok_or(format!("{code}: {key}: no `{name}`"))
                    };
                    plural.push((key.as_str(), form("one")?, form("other")?));
                }
                _ => return Err(format!("{code}: {key}: neither text nor plural forms").into()),
            }
        }
        let framework: toml::Table = std::fs::read_to_string(format!("lang/nd.{code}.toml"))?.parse()?;
        let mut nd = Vec::new();
        for (key, value) in &framework {
            nd.push((key.as_str(), value.as_str().ok_or(format!("nd.{code}: {key}: not a text"))?));
        }
        single.sort_unstable();
        nd.sort_unstable();
        plural.sort_unstable();
        let name = code.to_uppercase();
        writeln!(out, "static {name}: Catalog = Catalog {{ single: &{single:?}, plural: &{plural:?}, nd: &{nd:?} }};")?;
    }
    std::fs::write(PathBuf::from(std::env::var("OUT_DIR")?).join("catalogs.rs"), out)?;
    Ok(())
}
