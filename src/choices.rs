//! Serialized custom-choice parsing shared by FileChooser and Access
//! (`SPEC-PORTAL-001` FR-PORTAL-004/005/009).
//!
//! Portal choices have signature `a(ssa(ss)s)`: `(id, label, options, initial)`.
//! An empty `options` list represents a boolean choice using `"true"`/`"false"`.

use std::collections::HashMap;

use zbus::zvariant::{Array, OwnedValue, Value};

use crate::locale::DialogStrings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceGroup {
    pub id: String,
    pub label: String,
    pub options: Vec<(String, String)>,
    pub initial: String,
}

impl ChoiceGroup {
    pub fn is_boolean(&self) -> bool {
        self.options.is_empty()
    }

    /// Options with localized Yes/No labels for boolean choices.
    pub fn display_options(&self, strings: &DialogStrings) -> Vec<(String, String)> {
        if self.options.is_empty() {
            vec![
                ("true".to_owned(), strings.yes.to_owned()),
                ("false".to_owned(), strings.no.to_owned()),
            ]
        } else {
            self.options.clone()
        }
    }

    pub fn initial_label(&self, strings: &DialogStrings) -> String {
        self.display_options(strings)
            .into_iter()
            .find(|(id, _)| id == &self.initial)
            .map(|(_, label)| label)
            .unwrap_or_else(|| self.initial.clone())
    }
}

fn unwrap_value<'a, 'b>(mut value: &'a Value<'b>) -> &'a Value<'b> {
    while let Value::Value(inner) = value {
        value = inner;
    }
    value
}

fn value_string(value: &Value<'_>) -> Option<String> {
    match unwrap_value(value) {
        Value::Str(text) => Some(text.as_str().to_owned()),
        _ => None,
    }
}

fn pair_from_value(value: &Value<'_>) -> Option<(String, String)> {
    let Value::Structure(structure) = unwrap_value(value) else {
        return None;
    };
    let fields = structure.fields();
    let id = value_string(fields.first()?)?;
    let label = value_string(fields.get(1)?)?;
    if id.is_empty() || label.is_empty() {
        return None;
    }
    Some((id, label))
}

/// Parses the `choices` option value into normalized choice groups.
pub fn parse_choice_groups(value: &OwnedValue) -> Result<Vec<ChoiceGroup>, String> {
    let Value::Array(array) = unwrap_value(value) else {
        return Err("choices must be a serialized array".to_owned());
    };
    let mut groups = Vec::new();
    for item in array.iter() {
        let Value::Structure(structure) = unwrap_value(item) else {
            continue;
        };
        let fields = structure.fields();
        if fields.len() != 4 {
            continue;
        }
        let Some(id) = value_string(&fields[0]) else {
            continue;
        };
        let Some(label) = value_string(&fields[1]) else {
            continue;
        };
        if id.is_empty() || label.is_empty() {
            continue;
        }
        let Value::Array(option_array) = unwrap_value(&fields[2]) else {
            continue;
        };
        let mut options = Vec::new();
        for option in option_array.iter() {
            if let Some(pair) = pair_from_value(option) {
                options.push(pair);
            }
        }
        let initial = value_string(&fields[3]).unwrap_or_default();
        let initial = if options.is_empty() {
            if initial == "true" {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        } else if options.iter().any(|(option_id, _)| option_id == &initial) {
            initial
        } else {
            options
                .first()
                .map(|(option_id, _)| option_id.clone())
                .unwrap_or_default()
        };
        groups.push(ChoiceGroup {
            id,
            label,
            options,
            initial,
        });
    }
    Ok(groups)
}

pub fn initial_selection(groups: &[ChoiceGroup]) -> HashMap<String, String> {
    groups
        .iter()
        .map(|group| (group.id.clone(), group.initial.clone()))
        .collect()
}

/// Builds the `a(ss)` `choices` result value containing selected option IDs.
pub fn choices_result_value(
    groups: &[ChoiceGroup],
    selected: &HashMap<String, String>,
) -> Result<OwnedValue, String> {
    let pairs: Vec<(String, String)> = groups
        .iter()
        .map(|group| {
            (
                group.id.clone(),
                selected
                    .get(&group.id)
                    .cloned()
                    .unwrap_or_else(|| group.initial.clone()),
            )
        })
        .collect();
    let array: Array<'static> = pairs.into();
    OwnedValue::try_from(Value::Array(array))
        .map_err(|_| "failed to encode choice results".to_owned())
}

/// Helper to parse a choice option when present, ignoring malformed values
/// gracefully (callers log a generic diagnostic).
pub fn parse_optional_choices(options: &HashMap<String, OwnedValue>) -> (bool, Vec<ChoiceGroup>) {
    let Some(value) = options.get("choices") else {
        return (false, Vec::new());
    };
    match parse_choice_groups(value) {
        Ok(groups) => (true, groups),
        Err(_) => {
            tracing::warn!("ignoring invalid choices option");
            (true, Vec::new())
        }
    }
}

/// Builds one serialized choice item value; useful for tests and filters.
#[cfg(test)]
fn raw_choice_value(
    id: &str,
    label: &str,
    options: Vec<(&str, &str)>,
    initial: &str,
) -> Value<'static> {
    let pairs: Vec<(String, String)> = options
        .into_iter()
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .collect();
    let mut structure_builder = zbus::zvariant::StructureBuilder::new()
        .append_field(Value::from(id.to_owned()))
        .append_field(Value::from(label.to_owned()));
    let option_array: Array<'static> = pairs.into();
    structure_builder = structure_builder.append_field(Value::Array(option_array));
    let structure = structure_builder
        .append_field(Value::from(initial.to_owned()))
        .build()
        .unwrap();
    Value::Structure(structure)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-PORTAL-005, FR-PORTAL-009 — serialized normal and boolean
    /// choice groups parse with normalized initial selections.
    #[test]
    fn parses_normal_and_boolean_choices() {
        let values: Vec<Value<'static>> = vec![
            raw_choice_value(
                "encoding",
                "Encoding",
                vec![("utf8", "Unicode (UTF-8)"), ("latin15", "Western")],
                "latin15",
            ),
            raw_choice_value("reencode", "Reencode", vec![], "false"),
            raw_choice_value("bad", "", vec![("a", "A")], "a"),
        ];
        let array: Array<'static> = {
            let mut array = Array::new(values[0].value_signature());
            for value in values {
                array.append(value).unwrap();
            }
            array
        };
        let owned = OwnedValue::try_from(Value::Array(array)).unwrap();
        let groups = parse_choice_groups(&owned).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].id, "encoding");
        assert_eq!(groups[0].initial, "latin15");
        assert_eq!(groups[1].id, "reencode");
        assert!(groups[1].is_boolean());
        assert_eq!(groups[1].initial, "false");

        let selected = initial_selection(&groups);
        let result = choices_result_value(&groups, &selected).unwrap();
        let Value::Array(array) = &*result else {
            panic!("choices result must be an array");
        };
        let mut pairs = Vec::new();
        for item in array.iter() {
            let Value::Structure(structure) = unwrap_value(item) else {
                panic!("choice result item must be a structure");
            };
            let fields = structure.fields();
            pairs.push((
                value_string(&fields[0]).unwrap(),
                value_string(&fields[1]).unwrap(),
            ));
        }
        assert_eq!(
            pairs,
            vec![
                ("encoding".to_owned(), "latin15".to_owned()),
                ("reencode".to_owned(), "false".to_owned()),
            ]
        );
    }

    /// REQ: FR-PORTAL-005, FR-PORTAL-009 — missing initial option falls back to
    /// the first option; malformed top-level values are rejected.
    #[test]
    fn normalizes_missing_initial_and_rejects_malformed_arrays() {
        let item = raw_choice_value("id", "Label", vec![("a", "A"), ("b", "B")], "");
        let mut array = Array::new(item.value_signature());
        array.append(item).unwrap();
        let owned = OwnedValue::try_from(Value::Array(array)).unwrap();
        let groups = parse_choice_groups(&owned).unwrap();
        assert_eq!(groups[0].initial, "a");

        assert!(parse_choice_groups(&ov_bool()).is_err());
    }

    fn ov_bool() -> OwnedValue {
        OwnedValue::try_from(Value::from(true)).unwrap()
    }

    #[test]
    fn boolean_labels_follow_catalog() {
        let strings = DialogStrings::for_locale(crate::locale::Locale::Ja);
        let group = ChoiceGroup {
            id: "flag".to_owned(),
            label: "Flag".to_owned(),
            options: Vec::new(),
            initial: "true".to_owned(),
        };
        assert_eq!(group.initial_label(&strings), strings.yes);
        assert_eq!(
            group.display_options(&strings)[1],
            ("false".to_owned(), strings.no.to_owned())
        );
    }
}
