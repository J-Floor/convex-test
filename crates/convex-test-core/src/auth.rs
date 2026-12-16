use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Serialize;
use serde_json::{Map, Value as JsonValue};

/// Maps `UserIdentity` attributes to the JWT claims they are derived from.
const JWT_CLAIM_MAP: &[(&str, &str)] = &[
    ("subject", "sub"),
    ("issuer", "iss"),
    ("name", "name"),
    ("givenName", "given_name"),
    ("familyName", "family_name"),
    ("nickname", "nickname"),
    ("preferredUsername", "preferred_username"),
    ("profileUrl", "profile"),
    ("pictureUrl", "picture"),
    ("email", "email"),
    ("emailVerified", "email_verified"),
    ("gender", "gender"),
    ("birthday", "birthdate"),
    ("timezone", "zoneinfo"),
    ("language", "locale"),
    ("phoneNumber", "phone_number"),
    ("phoneNumberVerified", "phone_number_verified"),
    ("address", "address"),
    ("updatedAt", "updated_at"),
];

#[derive(Debug, Clone, Serialize)]
pub struct SynthesizedIdentity {
    pub identity: Map<String, JsonValue>,
    pub token: String,
}

/// Exact 32-bit JS `simpleHash` matching `convex-test/index.ts`.
pub fn simple_hash(s: &str) -> i32 {
    let mut hash: i32 = 0;
    for unit in s.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(unit as i32);
    }
    hash
}

fn base64url_encode(input: &str) -> String {
    URL_SAFE_NO_PAD.encode(input.as_bytes())
}

fn claim_name_for_attribute(attr: &str) -> &str {
    for &(k, v) in JWT_CLAIM_MAP {
        if k == attr {
            return v;
        }
    }
    attr
}

fn serialize_ordered_object(entries: &[(String, JsonValue)]) -> String {
    let mut out = String::from("{");
    for (i, (k, v)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
        out.push(':');
        out.push_str(&serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()));
    }
    out.push('}');
    out
}

fn upsert_ordered(entries: &mut Vec<(String, JsonValue)>, key: String, val: JsonValue) {
    if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
        *existing = val;
    } else {
        entries.push((key, val));
    }
}

/// Synthesizes full `UserIdentity` fields (`subject`, `issuer`, `tokenIdentifier`)
/// and builds the unsecured test JWT (`alg: "none"`), matching `withIdentity` + `createTestJwt`
/// including exact JS property insertion order.
pub fn synthesize_identity_ordered(
    entries: &[(String, JsonValue)],
    raw_identity_json: Option<&str>,
) -> SynthesizedIdentity {
    let serialized = match raw_identity_json {
        Some(raw) => raw.to_string(),
        None => serialize_ordered_object(entries),
    };

    let find_str = |name: &str| -> Option<String> {
        entries
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.as_str())
            .map(ToOwned::to_owned)
    };

    let subject = find_str("subject").unwrap_or_else(|| simple_hash(&serialized).to_string());
    let issuer = find_str("issuer").unwrap_or_else(|| "https://convex.test".to_string());
    let token_identifier =
        find_str("tokenIdentifier").unwrap_or_else(|| format!("{issuer}|{subject}"));

    // Mirror JS `{ ...identity, subject, issuer, tokenIdentifier }` insertion order.
    let mut ordered_full: Vec<(String, JsonValue)> = entries.to_vec();
    upsert_ordered(
        &mut ordered_full,
        "subject".to_string(),
        JsonValue::String(subject.clone()),
    );
    upsert_ordered(
        &mut ordered_full,
        "issuer".to_string(),
        JsonValue::String(issuer.clone()),
    );
    upsert_ordered(
        &mut ordered_full,
        "tokenIdentifier".to_string(),
        JsonValue::String(token_identifier.clone()),
    );

    let mut ordered_claims: Vec<(String, JsonValue)> = Vec::new();
    for (attr, val) in &ordered_full {
        if attr == "tokenIdentifier" {
            continue;
        }
        let claim = claim_name_for_attribute(attr).to_string();
        upsert_ordered(&mut ordered_claims, claim, val.clone());
    }
    upsert_ordered(
        &mut ordered_claims,
        "iss".to_string(),
        JsonValue::String(issuer),
    );
    upsert_ordered(
        &mut ordered_claims,
        "sub".to_string(),
        JsonValue::String(subject),
    );

    let header_json = r#"{"alg":"none","typ":"JWT"}"#;
    let payload_json = serialize_ordered_object(&ordered_claims);
    let token = format!(
        "{}.{}.",
        base64url_encode(header_json),
        base64url_encode(&payload_json)
    );

    let mut full_map = Map::new();
    for (k, v) in ordered_full {
        full_map.insert(k, v);
    }

    SynthesizedIdentity {
        identity: full_map,
        token,
    }
}

/// Convenience helper accepting a JSON `Map`.
pub fn synthesize_identity(partial: &Map<String, JsonValue>) -> SynthesizedIdentity {
    let entries: Vec<(String, JsonValue)> = partial
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    synthesize_identity_ordered(&entries, None)
}
