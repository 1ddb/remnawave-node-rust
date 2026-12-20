use std::collections::{BTreeSet, HashMap};

use rw_contract::xray_constants::XRAY_API_INBOUND_TAG;
use serde_json::{Map, Value};

const HOT_KEYS: [&str; 3] = ["inbounds", "outbounds", "routing"];
const UNIQUE_TAG_ERROR: &str = "inbound/outbound without a unique tag";

#[derive(Debug, Clone)]
pub struct HotReloadPlan {
    pub replaced_outbounds: Vec<String>,
    pub add_outbounds: Vec<Value>,
    pub routing: Option<Value>,
    pub removed_outbounds: Vec<String>,
    pub remove_inbounds: Vec<String>,
    pub add_inbounds: Vec<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct InboundUserHashes {
    pub current: HashMap<String, String>,
    pub incoming: HashMap<String, String>,
}

struct TagDiff {
    upsert: Vec<Value>,
    replaced: Vec<String>,
    removed: Vec<String>,
}

struct TagIndex<'a> {
    entries: Vec<(String, &'a Value)>,
    positions: HashMap<String, usize>,
}

impl<'a> TagIndex<'a> {
    fn new() -> Self {
        Self { entries: Vec::new(), positions: HashMap::new() }
    }

    fn insert(&mut self, tag: String, value: &'a Value) -> bool {
        if self.positions.contains_key(&tag) {
            return false;
        }
        let index = self.entries.len();
        self.positions.insert(tag.clone(), index);
        self.entries.push((tag, value));
        true
    }

    fn get(&self, tag: &str) -> Option<&'a Value> {
        self.positions.get(tag).map(|&index| self.entries[index].1)
    }

    fn contains(&self, tag: &str) -> bool {
        self.positions.contains_key(tag)
    }
}

pub fn plan_hot_reload(
    prev: &Value,
    next: &Value,
    users: &InboundUserHashes,
) -> Result<HotReloadPlan, String> {
    let prev_obj = prev.as_object();
    let next_obj = next.as_object();

    let mut keys: BTreeSet<&str> = BTreeSet::new();
    if let Some(object) = prev_obj {
        keys.extend(object.keys().map(String::as_str));
    }
    if let Some(object) = next_obj {
        keys.extend(object.keys().map(String::as_str));
    }

    for key in keys {
        if HOT_KEYS.contains(&key) {
            continue;
        }
        let prev_value = prev_obj.and_then(|object| object.get(key));
        let next_value = next_obj.and_then(|object| object.get(key));
        if !option_json_equal(prev_value, next_value) {
            return Err(format!("\"{key}\" changed"));
        }
    }

    let mut prev_routing = as_object_map(prev_obj.and_then(|object| object.get("routing")));
    let mut next_routing = as_object_map(next_obj.and_then(|object| object.get("routing")));

    let prev_rules = prev_routing.remove("rules");
    let prev_balancers = prev_routing.remove("balancers");
    let next_rules = next_routing.remove("rules");
    let next_balancers = next_routing.remove("balancers");

    if !json_equal(&Value::Object(prev_routing), &Value::Object(next_routing)) {
        return Err("routing settings besides rules/balancers changed".into());
    }

    let outbounds = diff_by_tag(
        prev_obj.and_then(|object| object.get("outbounds")),
        next_obj.and_then(|object| object.get("outbounds")),
        json_equal,
    )?;

    let inbounds = diff_by_tag(
        prev_obj.and_then(|object| object.get("inbounds")),
        next_obj.and_then(|object| object.get("inbounds")),
        |a, b| is_same_inbound(a, b, users),
    )?;

    let prev_first_outbound = first_tag(prev_obj.and_then(|object| object.get("outbounds")));
    let next_first_outbound = first_tag(next_obj.and_then(|object| object.get("outbounds")));
    if !option_value_equal(&prev_first_outbound, &next_first_outbound) {
        return Err("default (first) outbound changed".into());
    }

    if inbounds
        .replaced
        .iter()
        .chain(inbounds.removed.iter())
        .any(|tag| tag == XRAY_API_INBOUND_TAG)
    {
        return Err("API inbound changed".into());
    }

    let routing_changed = !option_json_equal(prev_rules.as_ref(), next_rules.as_ref())
        || !option_json_equal(prev_balancers.as_ref(), next_balancers.as_ref());

    let routing = if routing_changed {
        Some(as_object_value(next_obj.and_then(|object| object.get("routing"))))
    } else {
        None
    };

    let mut remove_inbounds = inbounds.replaced;
    remove_inbounds.extend(inbounds.removed);

    Ok(HotReloadPlan {
        replaced_outbounds: outbounds.replaced,
        add_outbounds: outbounds.upsert,
        routing,
        removed_outbounds: outbounds.removed,
        remove_inbounds,
        add_inbounds: inbounds.upsert,
    })
}

fn diff_by_tag<F>(
    prev_list: Option<&Value>,
    next_list: Option<&Value>,
    is_same: F,
) -> Result<TagDiff, String>
where
    F: Fn(&Value, &Value) -> bool,
{
    let prev_by_tag = index_by_tag(prev_list).ok_or_else(|| UNIQUE_TAG_ERROR.to_string())?;
    let next_by_tag = index_by_tag(next_list).ok_or_else(|| UNIQUE_TAG_ERROR.to_string())?;

    let mut diff = TagDiff { upsert: Vec::new(), replaced: Vec::new(), removed: Vec::new() };

    for (tag, item) in &next_by_tag.entries {
        match prev_by_tag.get(tag) {
            None => diff.upsert.push((*item).clone()),
            Some(old) => {
                if !is_same(old, item) {
                    diff.upsert.push((*item).clone());
                    diff.replaced.push(tag.clone());
                }
            }
        }
    }

    for (tag, _) in &prev_by_tag.entries {
        if !next_by_tag.contains(tag) {
            diff.removed.push(tag.clone());
        }
    }

    Ok(diff)
}

fn index_by_tag(list: Option<&Value>) -> Option<TagIndex<'_>> {
    let Some(Value::Array(items)) = list else {
        return Some(TagIndex::new());
    };

    let mut by_tag = TagIndex::new();
    for item in items {
        let tag = match item {
            Value::Object(object) => object.get("tag").and_then(Value::as_str),
            _ => None,
        };
        let tag = tag?;
        if tag.is_empty() || !by_tag.insert(tag.to_string(), item) {
            return None;
        }
    }

    Some(by_tag)
}

fn is_same_inbound(a: &Value, b: &Value, users: &InboundUserHashes) -> bool {
    let tag = b.get("tag").and_then(Value::as_str).unwrap_or("");
    let Some(incoming) = users.incoming.get(tag) else {
        return json_equal(a, b);
    };

    users.current.get(tag).map(String::as_str) == Some(incoming.as_str())
        && json_equal(&without_clients(a), &without_clients(b))
        && is_same_shared_clients(a, b)
}

fn without_clients(inbound: &Value) -> Value {
    let mut object = as_object_map(Some(inbound));
    let mut settings = as_object_map(inbound.get("settings"));
    settings.insert("clients".to_string(), Value::Null);
    object.insert("settings".to_string(), Value::Object(settings));
    Value::Object(object)
}

#[derive(Hash, PartialEq, Eq)]
enum ClientKey {
    Missing,
    Id(String),
}

fn client_key(client: &Value) -> ClientKey {
    match client.get("id") {
        Some(value) => ClientKey::Id(serde_json::to_string(value).unwrap_or_default()),
        None => ClientKey::Missing,
    }
}

fn is_same_shared_clients(a: &Value, b: &Value) -> bool {
    let mut prev_by_id = HashMap::new();
    for client in clients_of(a) {
        prev_by_id.insert(client_key(client), client);
    }

    clients_of(b).into_iter().all(|client| {
        let key = client_key(client);
        prev_by_id.get(&key).is_none_or(|prev| json_equal(prev, client))
    })
}

fn clients_of(inbound: &Value) -> Vec<&Value> {
    inbound
        .get("settings")
        .and_then(|settings| settings.get("clients"))
        .and_then(Value::as_array)
        .map(|clients| clients.iter().collect())
        .unwrap_or_default()
}

fn first_tag(list: Option<&Value>) -> Option<Value> {
    let Some(Value::Array(items)) = list else {
        return Some(Value::Null);
    };
    let first = items.first()?;
    first.as_object().and_then(|object| object.get("tag")).cloned()
}

fn as_object_map(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(object)) => object.clone(),
        _ => Map::new(),
    }
}

fn as_object_value(value: Option<&Value>) -> Value {
    Value::Object(as_object_map(value))
}

fn option_json_equal(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => json_equal(a, b),
        _ => false,
    }
}

fn option_value_equal(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => json_equal(a, b),
        _ => false,
    }
}

fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x == y {
                true
            } else {
                match (x.as_f64(), y.as_f64()) {
                    (Some(x), Some(y)) => x == y,
                    _ => false,
                }
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(x, y)| json_equal(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter().all(|(key, x_value)| {
                    y.get(key).is_some_and(|y_value| json_equal(x_value, y_value))
                })
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn config(inbounds: Value, outbounds: Value, routing: Value) -> Value {
        json!({
            "inbounds": inbounds,
            "outbounds": outbounds,
            "routing": routing,
            "policy": { "levels": {} },
        })
    }

    fn users(current: &[(&str, &str)], incoming: &[(&str, &str)]) -> InboundUserHashes {
        InboundUserHashes {
            current: current.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            incoming: incoming.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    fn default_config() -> Value {
        config(
            json!([{ "tag": "REMNAWAVE_API_INBOUND" }, { "tag": "in", "settings": { "clients": [] } }]),
            json!([{ "tag": "default" }, { "tag": "other" }]),
            json!({ "rules": [{ "outboundTag": "default" }] }),
        )
    }

    #[test]
    fn unchanged_config_produces_empty_plan() {
        let prev = default_config();
        let next = default_config();
        let plan = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap();
        assert!(plan.replaced_outbounds.is_empty());
        assert!(plan.add_outbounds.is_empty());
        assert!(plan.routing.is_none());
        assert!(plan.removed_outbounds.is_empty());
        assert!(plan.remove_inbounds.is_empty());
        assert!(plan.add_inbounds.is_empty());
    }

    #[test]
    fn changed_outbound_is_replaced() {
        let prev = default_config();
        let mut next = default_config();
        next["outbounds"][1] = json!({ "tag": "other", "protocol": "blackhole" });
        let plan = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap();
        assert_eq!(plan.replaced_outbounds, vec!["other".to_string()]);
        assert_eq!(plan.add_outbounds.len(), 1);
        assert_eq!(plan.add_outbounds[0]["tag"], "other");
        assert!(plan.removed_outbounds.is_empty());
    }

    #[test]
    fn added_and_removed_outbounds_are_planned() {
        let prev = default_config();
        let mut next = default_config();
        next["outbounds"] = json!([{ "tag": "default" }, { "tag": "new" }]);
        let plan = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap();
        assert_eq!(plan.add_outbounds.len(), 1);
        assert_eq!(plan.add_outbounds[0]["tag"], "new");
        assert_eq!(plan.removed_outbounds, vec!["other".to_string()]);
    }

    #[test]
    fn changed_rules_replace_routing() {
        let prev = default_config();
        let mut next = default_config();
        next["routing"]["rules"] = json!([{ "outboundTag": "other" }]);
        let plan = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap();
        let routing = plan.routing.unwrap();
        assert_eq!(routing["rules"][0]["outboundTag"], "other");
    }

    #[test]
    fn changed_non_hot_key_requires_restart() {
        let prev = default_config();
        let mut next = default_config();
        next["policy"]["levels"] = json!({ "0": {} });
        let err = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap_err();
        assert_eq!(err, "\"policy\" changed");
    }

    #[test]
    fn changed_routing_other_settings_requires_restart() {
        let prev = default_config();
        let mut next = default_config();
        next["routing"]["domainStrategy"] = json!("IPIfNonMatch");
        let err = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap_err();
        assert_eq!(err, "routing settings besides rules/balancers changed");
    }

    #[test]
    fn changed_first_outbound_requires_restart() {
        let prev = default_config();
        let mut next = default_config();
        next["outbounds"] = json!([{ "tag": "other" }, { "tag": "default" }]);
        let err = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap_err();
        assert_eq!(err, "default (first) outbound changed");
    }

    #[test]
    fn changed_api_inbound_requires_restart() {
        let prev = default_config();
        let mut next = default_config();
        next["inbounds"][0]["listen"] = json!("@other");
        let err = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap_err();
        assert_eq!(err, "API inbound changed");
    }

    #[test]
    fn user_only_inbound_change_is_ignored_when_hashes_match() {
        let prev = config(
            json!([{ "tag": "in", "settings": { "clients": [{ "id": "u1" }] } }]),
            json!([{ "tag": "default" }]),
            json!({ "rules": [] }),
        );
        let next = config(
            json!([{ "tag": "in", "settings": { "clients": [{ "id": "u1" }, { "id": "u2" }] } }]),
            json!([{ "tag": "default" }]),
            json!({ "rules": [] }),
        );
        let hashes = users(&[("in", "h2")], &[("in", "h2")]);
        let plan = plan_hot_reload(&prev, &next, &hashes).unwrap();
        assert!(plan.remove_inbounds.is_empty());
        assert!(plan.add_inbounds.is_empty());
    }

    #[test]
    fn changed_shared_client_properties_replace_inbound() {
        let prev = config(
            json!([{ "tag": "in", "settings": { "clients": [{ "id": "u1", "flow": "xtls" }] } }]),
            json!([{ "tag": "default" }]),
            json!({ "rules": [] }),
        );
        let next = config(
            json!([{ "tag": "in", "settings": { "clients": [{ "id": "u1", "flow": "none" }] } }]),
            json!([{ "tag": "default" }]),
            json!({ "rules": [] }),
        );
        let hashes = users(&[("in", "h1")], &[("in", "h1")]);
        let plan = plan_hot_reload(&prev, &next, &hashes).unwrap();
        assert_eq!(plan.remove_inbounds, vec!["in".to_string()]);
        assert_eq!(plan.add_inbounds.len(), 1);
    }

    #[test]
    fn duplicate_or_empty_tags_require_restart() {
        let prev = default_config();
        let mut next = default_config();
        next["outbounds"] = json!([{ "tag": "default" }, { "tag": "default" }]);
        let err = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap_err();
        assert_eq!(err, UNIQUE_TAG_ERROR);

        let mut next = default_config();
        next["outbounds"] = json!([{ "tag": "" }]);
        let err = plan_hot_reload(&prev, &next, &InboundUserHashes::default()).unwrap_err();
        assert_eq!(err, UNIQUE_TAG_ERROR);
    }
}
