use std::collections::HashSet;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SheetFieldSelector {
    pub block_instance_id: Option<String>,
    pub field_id: String,
}

fn sheet_selector_key(selector: &SheetFieldSelector) -> String {
    let field_id = selector.field_id.trim();
    match selector.block_instance_id.as_deref().map(str::trim) {
        Some(instance_id) if !instance_id.is_empty() => format!("{instance_id}.{field_id}"),
        _ => field_id.to_string(),
    }
}

pub fn validate_sheet_field_selectors(selectors: &[SheetFieldSelector]) -> Result<Vec<String>, String> {
    let mut keys = Vec::with_capacity(selectors.len());
    let mut seen = HashSet::new();
    for selector in selectors {
        let field_id = selector.field_id.trim();
        if field_id.is_empty() {
            return Err("sheet field selector field_id must not be empty".to_string());
        }
        if matches!(
            selector.block_instance_id.as_deref().map(str::trim),
            Some("")
        ) {
            return Err("sheet field selector block_instance_id must not be empty when present".to_string());
        }
        let key = sheet_selector_key(selector);
        if !seen.insert(key.clone()) {
            return Err(format!(
                "duplicate sheet field selector for field_id={key}"
            ));
        }
        keys.push(key);
    }
    Ok(keys)
}
