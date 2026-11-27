use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Tables in dump order (with `--no-schema`, parents before children).
    pub tables: Vec<Table>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub name: String,
    /// Raw SQL condition; the whole table is dumped when absent.
    #[serde(rename = "where")]
    pub filter: Option<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid config {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(text)?;
        for (i, table) in config.tables.iter().enumerate() {
            if config.tables[..i].iter().any(|t| t.name == table.name) {
                anyhow::bail!("table `{}` is listed twice", table.name);
            }
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Config> {
        Config::parse(s)
    }

    #[test]
    fn rejects_duplicate_table() {
        let err =
            parse(r#"{"tables": [{"name": "t"}, {"name": "u"}, {"name": "t", "where": "1 = 0"}]}"#)
                .unwrap_err();
        assert_eq!(err.to_string(), "table `t` is listed twice");
    }

    #[test]
    fn parses_tables_in_order() {
        let c = parse(
            r#"{"tables": [
                {"name": "customers", "where": "id IN (1, 2)"},
                {"name": "countries"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            c.tables,
            vec![
                Table {
                    name: "customers".into(),
                    filter: Some("id IN (1, 2)".into())
                },
                Table {
                    name: "countries".into(),
                    filter: None
                },
            ]
        );
    }

    #[test]
    fn rejects_unknown_table_field() {
        let err = parse(r#"{"tables": [{"name": "t", "were": "id = 1"}]}"#).unwrap_err();
        assert!(err.to_string().contains("unknown field `were`"), "{err}");
    }

    #[test]
    fn rejects_unknown_top_level_field() {
        assert!(parse(r#"{"tables": [], "extra": 1}"#).is_err());
    }

    #[test]
    fn requires_name() {
        assert!(parse(r#"{"tables": [{"where": "1=1"}]}"#).is_err());
    }
}
