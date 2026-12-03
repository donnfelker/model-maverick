//! The internal audit lines (reference Part 5 §10.2, §7): INFO `internal provisioning
//! write` with `audit=true`, `actor` (the internal token label), `acting_party` when the
//! seam request named one (v1.1 spec §4.4, D54), `action`, then the action's subject
//! pairs (counts for the default pool, pools, and weights). Handlers call these only after
//! the write succeeded. [`JsonField`] carries a list or object attribute as raw JSON for
//! other structured lines.

use std::fmt;

use maverick_domain::keys::KeyScope;
use serde::Serialize;

/// The first character of a [`JsonField`]'s `Debug` text. The engine's slog layer
/// writes the rest of the text as raw JSON instead of a string, as Go `slog` did for a
/// slice or struct attribute.
pub const JSON_FIELD_MARK: char = '\u{1e}';

/// A structured attribute (a list or an object) that the log line carries as JSON.
pub struct JsonField(String);

impl JsonField {
    /// Go `json.Marshal` text of `value`: struct fields in declaration order, and `<`,
    /// `>`, `&`, U+2028, and U+2029 escaped.
    pub fn of(value: &impl Serialize) -> Self {
        let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
        JsonField(escape_like_go(&text))
    }

    pub fn as_json(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for JsonField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{JSON_FIELD_MARK}{}", self.0)
    }
}

/// These characters appear only inside JSON strings, so replacing them in the whole
/// text escapes exactly the string contents.
fn escape_like_go(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

/// Who made a provisioning write. `label` is the internal token's label (or `cli:<user>`,
/// or `bootstrap`). `acting_party` is the seam's optional `X-Maverick-Acting-Party` value
/// (v1.1 spec §4.4, D54), written verbatim beside it; `None` leaves the field out of the
/// line, so a write without one logs exactly what it did before.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Actor<'a> {
    pub label: &'a str,
    pub acting_party: Option<&'a str>,
}

impl<'a> From<&'a str> for Actor<'a> {
    /// An actor with no acting party: the CLI and the replica bootstrap.
    fn from(label: &'a str) -> Self {
        Actor {
            label,
            acting_party: None,
        }
    }
}

/// `tenant.create` (tenant_id, name, default_pool_columns: the default pool's column
/// count).
pub fn tenant_create(actor: Actor<'_>, tenant_id: &str, name: &str, default_pool_columns: usize) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "tenant.create",
        tenant_id,
        name,
        default_pool_columns,
        "internal provisioning write"
    );
}

/// `tenant.suspend` (tenant_id, status).
pub fn tenant_suspend(actor: Actor<'_>, tenant_id: &str, status: &str) {
    tenant_status(actor, "tenant.suspend", tenant_id, status);
}

/// `tenant.activate` (tenant_id, status).
pub fn tenant_activate(actor: Actor<'_>, tenant_id: &str, status: &str) {
    tenant_status(actor, "tenant.activate", tenant_id, status);
}

fn tenant_status(actor: Actor<'_>, action: &str, tenant_id: &str, status: &str) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action,
        tenant_id,
        status,
        "internal provisioning write"
    );
}

/// `api_key.issue` (tenant_id, api_key_id, name, last4, and the v1.1 `scope`, D53).
pub fn api_key_issue(
    actor: Actor<'_>,
    tenant_id: &str,
    api_key_id: &str,
    name: &str,
    last4: &str,
    scope: KeyScope,
) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "api_key.issue",
        tenant_id,
        api_key_id,
        name,
        last4,
        scope = scope.as_str(),
        "internal provisioning write"
    );
}

/// `api_key.revoke` (tenant_id, api_key_id).
pub fn api_key_revoke(actor: Actor<'_>, tenant_id: &str, api_key_id: &str) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "api_key.revoke",
        tenant_id,
        api_key_id,
        "internal provisioning write"
    );
}

/// `tenant.pools.replace` (tenant_id, pools: the stored pool count).
pub fn pools_replace(actor: Actor<'_>, tenant_id: &str, pools: usize) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "tenant.pools.replace",
        tenant_id,
        pools,
        "internal provisioning write"
    );
}

/// `tenant.weights.replace` (tenant_id, weights: the stored row count).
pub fn weights_replace(actor: Actor<'_>, tenant_id: &str, weights: usize) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "tenant.weights.replace",
        tenant_id,
        weights,
        "internal provisioning write"
    );
}

/// `tenant.constraints.replace` (tenant_id).
pub fn constraints_replace(actor: Actor<'_>, tenant_id: &str) {
    tenant_only(actor, "tenant.constraints.replace", tenant_id);
}

/// `tenant.limits.replace` (tenant_id), for the Rust-only limits endpoint.
pub fn limits_replace(actor: Actor<'_>, tenant_id: &str) {
    tenant_only(actor, "tenant.limits.replace", tenant_id);
}

fn tenant_only(actor: Actor<'_>, action: &str, tenant_id: &str) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action,
        tenant_id,
        "internal provisioning write"
    );
}

/// `column.create` (column_id, provider, model_id, endpoint, status).
pub fn column_create(
    actor: Actor<'_>,
    column_id: &str,
    provider: &str,
    model_id: &str,
    endpoint: &str,
    status: &str,
) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "column.create",
        column_id,
        provider,
        model_id,
        endpoint,
        status,
        "internal provisioning write"
    );
}

/// `column.update` (column_id, status).
pub fn column_update(actor: Actor<'_>, column_id: &str, status: &str) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "column.update",
        column_id,
        status,
        "internal provisioning write"
    );
}

/// `corpus.activate` (corpus_version).
pub fn corpus_activate(actor: Actor<'_>, corpus_version: &str) {
    tracing::info!(
        audit = true,
        actor = actor.label,
        acting_party = actor.acting_party,
        action = "corpus.activate",
        corpus_version,
        "internal provisioning write"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct Pool<'a> {
        name: &'a str,
        columns: Vec<&'a str>,
        default: bool,
    }

    #[test]
    fn json_fields_keep_field_order_and_go_escaping() {
        let pools = [Pool {
            name: "a<b>&c",
            columns: vec!["col_1"],
            default: true,
        }];
        let field = JsonField::of(&pools);
        assert_eq!(
            field.as_json(),
            r#"[{"name":"a\u003cb\u003e\u0026c","columns":["col_1"],"default":true}]"#
        );
        assert_eq!(format!("{field:?}"), format!("\u{1e}{}", field.as_json()));
    }

    #[test]
    fn line_separators_are_escaped() {
        assert_eq!(
            JsonField::of(&["x\u{2028}y\u{2029}"]).as_json(),
            r#"["x\u2028y\u2029"]"#
        );
    }
}
