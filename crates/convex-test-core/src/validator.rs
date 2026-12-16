use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value as JsonValue;

use crate::error::{ConvexError, Result};
use crate::value::{
    from_convex_json, is_valid_identifier, table_name_from_id, to_convex_json, ConvexValue,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectFieldType {
    pub field_type: ValidatorJson,
    pub optional: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum ValidatorJson {
    #[serde(rename = "null")]
    Null,
    #[serde(rename = "number")]
    Number,
    #[serde(rename = "bigint")]
    BigInt,
    #[serde(rename = "commitTs")]
    CommitTs,
    #[serde(rename = "boolean")]
    Boolean,
    #[serde(rename = "string")]
    String,
    #[serde(rename = "bytes")]
    Bytes,
    #[serde(rename = "function")]
    Function,
    #[serde(rename = "any")]
    Any,
    #[serde(rename = "literal")]
    Literal { value: JsonValue },
    #[serde(rename = "id")]
    Id {
        #[serde(rename = "tableName")]
        table_name: String,
    },
    #[serde(rename = "array")]
    Array { value: Box<ValidatorJson> },
    #[serde(rename = "record")]
    Record {
        keys: Box<ValidatorJson>,
        values: Box<ObjectFieldType>,
    },
    #[serde(rename = "object")]
    Object {
        value: BTreeMap<String, ObjectFieldType>,
    },
    #[serde(rename = "union")]
    Union { value: Vec<ValidatorJson> },
}

impl ValidatorJson {
    pub fn type_name(&self) -> &'static str {
        match self {
            ValidatorJson::Null => "null",
            ValidatorJson::Number => "number",
            ValidatorJson::BigInt => "bigint",
            ValidatorJson::CommitTs => "commitTs",
            ValidatorJson::Boolean => "boolean",
            ValidatorJson::String => "string",
            ValidatorJson::Bytes => "bytes",
            ValidatorJson::Function => "function",
            ValidatorJson::Any => "any",
            ValidatorJson::Literal { .. } => "literal",
            ValidatorJson::Id { .. } => "id",
            ValidatorJson::Array { .. } => "array",
            ValidatorJson::Record { .. } => "record",
            ValidatorJson::Object { .. } => "object",
            ValidatorJson::Union { .. } => "union",
        }
    }
}

/// Validates field names at the top level of a table document validator (or union thereof).
pub fn validate_field_names(validator: &ValidatorJson) -> Result<()> {
    match validator {
        ValidatorJson::Object { value } => {
            for field_name in value.keys() {
                if !is_valid_identifier(field_name) {
                    return Err(ConvexError::new(format!(
                        "Field names must be valid identifiers, got \"{field_name}\""
                    )));
                }
            }
        }
        ValidatorJson::Union { value } => {
            for v in value {
                validate_field_names(v)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Walks the entire validator definition up front, rejecting invalid record validators.
pub fn validate_validator_definition(validator: &ValidatorJson) -> Result<()> {
    match validator {
        ValidatorJson::Array { value } => validate_validator_definition(value),
        ValidatorJson::Union { value } => {
            for v in value {
                validate_validator_definition(v)?;
            }
            Ok(())
        }
        ValidatorJson::Object { value } => {
            for field in value.values() {
                validate_validator_definition(&field.field_type)?;
            }
            Ok(())
        }
        ValidatorJson::Record { keys, values } => {
            validate_record_definition(keys)?;
            validate_validator_definition(keys)?;
            validate_validator_definition(&values.field_type)
        }
        _ => Ok(()),
    }
}

fn validate_record_definition(keys: &ValidatorJson) -> Result<()> {
    if !is_string_subtype(keys) {
        return Err(ConvexError::new(format!(
            "Records can only have string keys. Your validator contains a record with key typed as `{}`, which is not a subtype of `v.string()`",
            keys.type_name()
        )));
    }
    if has_string_literal(keys) {
        return Err(ConvexError::new("Records cannot have string literal keys"));
    }
    Ok(())
}

fn is_string_subtype(validator: &ValidatorJson) -> bool {
    match validator {
        ValidatorJson::String | ValidatorJson::Id { .. } => true,
        ValidatorJson::Literal { value } => value.is_string(),
        ValidatorJson::Union { value } => value.iter().all(is_string_subtype),
        _ => false,
    }
}

fn has_string_literal(validator: &ValidatorJson) -> bool {
    match validator {
        ValidatorJson::Literal { value } => value.is_string(),
        ValidatorJson::Union { value } => value.iter().any(has_string_literal),
        _ => false,
    }
}

/// Validates a `ConvexValue` against a `ValidatorJson` with exact `convex-test` error messages.
pub fn validate_validator(validator: &ValidatorJson, value: &ConvexValue) -> Result<()> {
    match validator {
        ValidatorJson::Null => {
            if !matches!(value, ConvexValue::Null) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `null`, got `{}`",
                    value.format_js_string()
                )));
            }
            Ok(())
        }
        ValidatorJson::Number => {
            if !matches!(value, ConvexValue::Float64(_)) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `number`, got `{}`",
                    value.format_js_string()
                )));
            }
            Ok(())
        }
        ValidatorJson::BigInt => {
            if !matches!(value, ConvexValue::Int64(_)) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `bigint`, got `{}`",
                    value.format_js_string()
                )));
            }
            Ok(())
        }
        ValidatorJson::CommitTs => {
            if !matches!(
                value,
                ConvexValue::Int64(_) | ConvexValue::CommitTsPlaceholder
            ) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `v.commitTs()`, got `{}`",
                    value.format_js_string()
                )));
            }
            Ok(())
        }
        ValidatorJson::Boolean => {
            if !matches!(value, ConvexValue::Boolean(_)) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `boolean`, got `{}`",
                    value.format_js_string()
                )));
            }
            Ok(())
        }
        ValidatorJson::String => {
            if !matches!(value, ConvexValue::String(_)) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `string`, got `{}`",
                    value.format_js_string()
                )));
            }
            Ok(())
        }
        ValidatorJson::Bytes => {
            if !matches!(value, ConvexValue::Bytes(_)) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `ArrayBuffer`, got `{}`",
                    value.format_js_string()
                )));
            }
            Ok(())
        }
        ValidatorJson::Function => match value {
            ConvexValue::String(s) if s.starts_with("function://") => Ok(()),
            _ => Err(ConvexError::new(format!(
                "Validator error: Expected `v.function()`, got `{}`",
                value.format_js_string()
            ))),
        },
        ValidatorJson::Any => Ok(()),
        ValidatorJson::Literal {
            value: expected_json,
        } => {
            let expected = from_convex_json(expected_json, false)?;
            if !value.same_value(&expected) {
                return Err(ConvexError::new(format!(
                    "Validator error: Expected `{}`, got `{}`",
                    expected.format_literal(),
                    value.format_literal()
                )));
            }
            Ok(())
        }
        ValidatorJson::Id { table_name } => match value {
            ConvexValue::String(s) => {
                if table_name_from_id(s) != Some(table_name.as_str()) {
                    return Err(ConvexError::new(format!(
                        "Validator error: Expected ID for table \"{table_name}\", got `{s}`"
                    )));
                }
                Ok(())
            }
            _ => Err(ConvexError::new(format!(
                "Validator error: Expected `string`, got `{}`",
                value.format_js_string()
            ))),
        },
        ValidatorJson::Array { value: elem_v } => match value {
            ConvexValue::Array(items) => {
                for item in items {
                    validate_validator(elem_v, item)?;
                }
                Ok(())
            }
            _ => Err(ConvexError::new(format!(
                "Validator error: Expected `Array`, got `{}`",
                value.format_js_string()
            ))),
        },
        ValidatorJson::Record { keys, values } => match value {
            ConvexValue::Object(map) => {
                for (k, entry) in map {
                    if matches!(entry, ConvexValue::Undefined) {
                        continue;
                    }
                    validate_validator(keys, &ConvexValue::String(k.clone()))?;
                    validate_validator(&values.field_type, entry)?;
                }
                Ok(())
            }
            _ => Err(ConvexError::new(format!(
                "Validator error: Expected a plain old JavaScript `object`, got `{}`",
                value.format_js_string()
            ))),
        },
        ValidatorJson::Union { value: variants } => {
            for v in variants {
                if validate_validator(v, value).is_ok() {
                    return Ok(());
                }
            }
            let type_list = variants
                .iter()
                .map(ValidatorJson::type_name)
                .collect::<Vec<_>>()
                .join(", ");
            let got = serde_json::to_string(&to_convex_json(value))
                .unwrap_or_else(|_| value.format_js_string());
            Err(ConvexError::new(format!(
                "Validator error: Expected one of {type_list}, got `{got}`"
            )))
        }
        ValidatorJson::Object { value: fields } => match value {
            ConvexValue::Object(map) => {
                for (k, spec) in fields {
                    match map.get(k) {
                        None | Some(ConvexValue::Undefined) => {
                            if !spec.optional {
                                return Err(ConvexError::new(format!(
                                    "Validator error: Missing required field `{k}` in object"
                                )));
                            }
                        }
                        Some(v) => {
                            validate_validator(&spec.field_type, v)?;
                        }
                    }
                }
                for k in map.keys() {
                    if !fields.contains_key(k) {
                        return Err(ConvexError::new(format!(
                            "Validator error: Unexpected field `{k}` in object"
                        )));
                    }
                }
                Ok(())
            }
            ConvexValue::Null
            | ConvexValue::Array(_)
            | ConvexValue::Bytes(_)
            | ConvexValue::CommitTsPlaceholder
            | ConvexValue::NonSimpleObject(_) => Err(ConvexError::new(format!(
                "Validator error: Expected a plain old JavaScript `object`, got `{}`",
                value.format_js_string()
            ))),
            _ => Err(ConvexError::new(format!(
                "Validator error: Expected `object`, got `{}`",
                value.format_js_string()
            ))),
        },
    }
}
