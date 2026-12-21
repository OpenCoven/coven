//! Familiar orders: read-only enforcement of the `opencoven.familiar_orders.v1`
//! registry against a COVEN_HOME, surfaced by `coven doctor`.
//!
//! The rules match the reference validator that shipped with the canon bundle
//! (`validate-orders.py`):
//!
//! 1. `orders.toml` is well formed: known schema, unique lowercase order keys,
//!    unique role keys inside each order, sane cardinality, and `supreme`
//!    holding exactly one familiar.
//! 2. Every `[[familiar]]` in `familiars.toml` declares exactly one known
//!    `order`.
//! 3. Each order's familiar count is within its min/max (max 0 = no limit).
//! 4. Every canon `roles/familiars/<id>/<role>/ROLE.md` declares `familiar`
//!    equal to `<id>`, `order` equal to that familiar's order, and an
//!    `order_role` from that order's catalog, each exactly once.
//! 5. If a familiar's `IDENTITY.md` has a `- **Order:**` line, it names the
//!    same order.
//!
//! This module reads only. It never repairs, and it deliberately parses
//! `familiars.toml` on its own instead of extending `FamiliarEntry`, so Ward's
//! serialized roster commitment stays byte-identical.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

pub(crate) const SCHEMA: &str = "opencoven.familiar_orders.v1";
pub(crate) const REGISTRY_FILE: &str = "orders.toml";
const SUPREME: &str = "supreme";

static FRONTMATTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A---\r?\n((?s).*?)\r?\n---").expect("valid frontmatter regex"));
static IDENTITY_ORDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^- \*\*Order:\*\*[ \t]*([^\r\n]*)\r?$").expect("valid order-line regex")
});

/// Outcome of checking a COVEN_HOME against its orders registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OrdersStatus {
    /// `orders.toml` is absent: the canon has not been installed yet.
    NotInstalled,
    Valid(OrdersSummary),
    /// One message per violated rule instance, in rule order.
    Invalid(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrdersSummary {
    pub(crate) orders: usize,
    pub(crate) familiars: usize,
    pub(crate) roles: usize,
    /// Member count per order, in registry order.
    pub(crate) members: Vec<(String, usize)>,
}

pub(crate) fn registry_path(coven_home: &Path) -> PathBuf {
    coven_home.join(REGISTRY_FILE)
}

struct Order {
    name: String,
    min: Option<i64>,
    max: Option<i64>,
    roles: BTreeSet<String>,
}

/// Lowercase snake key: `^[a-z][a-z0-9]*(?:_[a-z0-9]+)*$`.
pub(crate) fn is_key(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some('a'..='z'))
        && value
            .chars()
            .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
        && !value.ends_with('_')
        && !value.contains("__")
}

fn non_empty_str<'a>(table: &'a toml::Table, field: &str) -> Option<&'a str> {
    table
        .get(field)
        .and_then(toml::Value::as_str)
        .filter(|value| !value.is_empty())
}

fn tables<'a>(table: &'a toml::Table, field: &str) -> Vec<&'a toml::Table> {
    table
        .get(field)
        .and_then(toml::Value::as_array)
        .map(|items| items.iter().filter_map(toml::Value::as_table).collect())
        .unwrap_or_default()
}

/// `key: value` lines of a leading `---` block. `None` when there is no block.
fn frontmatter(text: &str) -> Option<HashMap<String, Vec<String>>> {
    let block = FRONTMATTER.captures(text)?.get(1)?.as_str();
    let mut fields: HashMap<String, Vec<String>> = HashMap::new();
    for line in block.lines() {
        // Count the key before inspecting the value. A blank or malformed
        // second declaration must not silently disappear.
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim_end();
        if !matches!(key, "familiar" | "order" | "order_role") {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        fields
            .entry(key.to_owned())
            .or_default()
            .push(value.to_owned());
    }
    Some(fields)
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => dirs_next::home_dir()
            .map(|home| home.join(rest.trim_start_matches('/')))
            .unwrap_or_else(|| PathBuf::from(path)),
        _ => PathBuf::from(path),
    }
}

/// Canon directories are optional. An unreadable directory is not an empty one.
fn directories(root: &Path, errors: &mut Vec<String>) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            errors.push(format!("could not list canonical roles: {error}"));
            return Vec::new();
        }
    };
    let mut dirs = Vec::new();
    for entry in entries {
        match entry.and_then(|entry| Ok((entry.path(), entry.path().metadata()?))) {
            Ok((path, metadata)) if metadata.is_dir() => dirs.push(path),
            Ok(_) => {}
            Err(error) => errors.push(format!("could not inspect canonical role: {error}")),
        }
    }
    dirs.sort();
    dirs
}

/// Check `coven_home` against its installed orders registry. Reads only.
pub(crate) fn check(coven_home: &Path) -> OrdersStatus {
    let registry = registry_path(coven_home);
    let text = match std::fs::read_to_string(&registry) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return OrdersStatus::NotInstalled;
        }
        Err(error) => {
            return OrdersStatus::Invalid(vec![format!("could not read {REGISTRY_FILE}: {error}")]);
        }
    };
    check_candidate(coven_home, &text, None)
}

/// Run all Doctor rules against staged text before the roster is published.
pub(crate) fn check_candidate(
    coven_home: &Path,
    text: &str,
    proposed: Option<&str>,
) -> OrdersStatus {
    let mut errors = Vec::new();

    // 1. Registry.
    let registry: toml::Table = match text.parse() {
        Ok(table) => table,
        Err(error) => {
            return OrdersStatus::Invalid(vec![format!(
                "{REGISTRY_FILE} is not valid TOML: {}",
                error.message()
            )]);
        }
    };
    let schema = registry.get("schema").and_then(toml::Value::as_str);
    if schema != Some(SCHEMA) {
        errors.push(format!(
            "{REGISTRY_FILE} schema is {}, expected {SCHEMA:?}",
            schema.map_or_else(|| "missing".to_string(), |schema| format!("{schema:?}"))
        ));
    }
    // Registry order is kept for the per-order summary.
    let mut order_keys: Vec<String> = Vec::new();
    let mut orders: HashMap<String, Order> = HashMap::new();
    for (index, order) in tables(&registry, "order").into_iter().enumerate() {
        let key = order.get("key").and_then(toml::Value::as_str).unwrap_or("");
        if !is_key(key) {
            errors.push(format!("order[{index}] bad key {key:?}"));
            continue;
        }
        if orders.contains_key(key) {
            errors.push(format!("order {key} declared twice"));
        }
        let min = order.get("min_familiars").and_then(toml::Value::as_integer);
        let max = order.get("max_familiars").and_then(toml::Value::as_integer);
        let sane = matches!((min, max), (Some(lo), Some(hi)) if lo >= 0 && hi >= 0 && (hi == 0 || lo <= hi));
        if !sane {
            let show =
                |value: Option<i64>| value.map_or_else(|| "?".to_string(), |v| v.to_string());
            errors.push(format!(
                "order {key} bad cardinality min={} max={}",
                show(min),
                show(max)
            ));
        }
        for field in ["name", "emblem", "verb", "purpose"] {
            if non_empty_str(order, field).is_none() {
                errors.push(format!("order {key} missing {field}"));
            }
        }
        let mut roles = BTreeSet::new();
        for role in tables(order, "role") {
            let role_key = role.get("key").and_then(toml::Value::as_str).unwrap_or("");
            if !is_key(role_key) {
                errors.push(format!("order {key} bad role key {role_key:?}"));
            } else if roles.contains(role_key) {
                errors.push(format!("order {key} role {role_key} declared twice"));
            } else if non_empty_str(role, "name").is_none()
                || non_empty_str(role, "purpose").is_none()
            {
                errors.push(format!(
                    "order {key} role {role_key} missing name or purpose"
                ));
            }
            roles.insert(role_key.to_string());
        }
        if roles.is_empty() {
            errors.push(format!("order {key} has no roles"));
        }
        if !orders.contains_key(key) {
            order_keys.push(key.to_string());
        }
        orders.insert(
            key.to_string(),
            Order {
                name: non_empty_str(order, "name").unwrap_or_default().to_string(),
                min,
                max,
                roles,
            },
        );
    }
    match orders.get(SUPREME) {
        None => errors.push(format!("order {SUPREME} missing")),
        Some(supreme) if supreme.min != Some(1) || supreme.max != Some(1) => errors.push(format!(
            "order {SUPREME} must hold exactly one familiar (min 1, max 1)"
        )),
        Some(_) => {}
    }

    // 2. Roster. Parsed here, not through `FamiliarEntry`, which must not grow
    // an `order` field (Ward's roster commitment serializes it).
    let roster: toml::Table = match proposed
        .map_or_else(
            || std::fs::read_to_string(coven_home.join("familiars.toml")),
            |text| Ok(text.to_owned()),
        )
        .map_err(|error| error.to_string())
        .and_then(|text| {
            text.parse::<toml::Table>()
                .map_err(|error| error.message().to_string())
        }) {
        Ok(roster) => roster,
        Err(error) => {
            errors.push(format!("could not read familiars.toml: {error}"));
            return OrdersStatus::Invalid(errors);
        }
    };
    let mut familiar_order: BTreeMap<String, String> = BTreeMap::new();
    let mut workspaces: HashMap<String, PathBuf> = HashMap::new();
    for familiar in tables(&roster, "familiar") {
        let Some(id) = non_empty_str(familiar, "id") else {
            errors.push("familiar has no id".to_string());
            continue;
        };
        if Path::new(id).file_name().and_then(|name| name.to_str()) != Some(id) {
            errors.push(format!("invalid familiar id {id:?}"));
            continue;
        }
        let id = id.to_owned();
        if familiar_order.contains_key(&id) {
            errors.push(format!("familiar {id} declared twice"));
            continue;
        }
        let Some(order) = non_empty_str(familiar, "order") else {
            errors.push(format!("familiar {id} declares no order"));
            continue;
        };
        if !orders.contains_key(order) {
            errors.push(format!(
                "familiar {id} order {order:?} is not a known order"
            ));
            continue;
        }
        if let Some(workspace) = non_empty_str(familiar, "workspace") {
            workspaces.insert(id.clone(), expand_home(workspace));
        }
        familiar_order.insert(id, order.to_string());
    }

    // 3. Cardinality.
    let members: Vec<(String, usize)> = order_keys
        .iter()
        .map(|key| {
            let count = familiar_order
                .values()
                .filter(|order| *order == key)
                .count();
            (key.clone(), count)
        })
        .collect();
    for (key, count) in &members {
        let order = &orders[key];
        let lo = order.min.unwrap_or(0);
        let hi = order.max.unwrap_or(0);
        let count_i = i64::try_from(*count).unwrap_or(i64::MAX);
        if count_i < lo || (hi != 0 && count_i > hi) {
            let held: Vec<&str> = familiar_order
                .iter()
                .filter(|(_, order)| *order == key)
                .map(|(id, _)| id.as_str())
                .collect();
            let allowed_max = if hi == 0 {
                "any".to_string()
            } else {
                hi.to_string()
            };
            errors.push(format!(
                "order {key} holds {count} familiar(s) {held:?}, allowed {lo}..{allowed_max}"
            ));
        }
    }

    // 4. Canon roles.
    let mut role_count = 0;
    let roles_root = coven_home.join("roles").join("familiars");
    for member_dir in directories(&roles_root, &mut errors) {
        let Some(id) = member_dir.file_name().and_then(|name| name.to_str()) else {
            errors.push("invalid canonical familiar directory name".to_string());
            continue;
        };
        for role_dir in directories(&member_dir, &mut errors) {
            let role_file = role_dir.join("ROLE.md");
            let tag = format!(
                "{id}:{}",
                role_dir.file_name().unwrap_or_default().to_string_lossy()
            );
            match role_file.try_exists() {
                Ok(false) => continue,
                Err(error) => {
                    errors.push(format!("{tag} ROLE.md could not be inspected: {error}"));
                    continue;
                }
                Ok(true) => {}
            }
            role_count += 1;
            let Some(own_order) = familiar_order.get(id) else {
                errors.push(format!("{tag} has no familiar in the roster"));
                continue;
            };
            let text = match std::fs::read_to_string(&role_file) {
                Ok(text) => text,
                Err(error) => {
                    errors.push(format!("{tag} ROLE.md could not be read: {error}"));
                    continue;
                }
            };
            let Some(fields) = frontmatter(&text) else {
                errors.push(format!("{tag} has no frontmatter"));
                continue;
            };
            let first = |field: &str| fields.get(field).and_then(|values| values.first());
            for field in ["familiar", "order", "order_role"] {
                let found = fields.get(field).map_or(0, Vec::len);
                if found != 1 {
                    errors.push(format!(
                        "{tag} must declare {field} exactly once (found {found})"
                    ));
                }
            }
            if let Some(familiar) = first("familiar").filter(|familiar| *familiar != id) {
                errors.push(format!("{tag} familiar is {familiar:?}, expected {id:?}"));
            }
            let declared_order = first("order");
            if let Some(order) = declared_order.filter(|order| *order != own_order) {
                errors.push(format!(
                    "{tag} order is {order:?}, but {id} belongs to {own_order:?}"
                ));
            }
            if let (Some(order_role), Some(catalog)) = (
                first("order_role"),
                declared_order.and_then(|order| orders.get(order)),
            ) {
                if !catalog.roles.contains(order_role) {
                    let allowed = catalog.roles.iter().cloned().collect::<Vec<_>>().join(", ");
                    errors.push(format!(
                        "{tag} order_role {order_role:?} is not in {} ({allowed})",
                        declared_order.expect("catalog implies an order")
                    ));
                }
            }
        }
    }

    // 5. IDENTITY.md `Order:` line, when present.
    for (id, order) in &familiar_order {
        let identity = workspaces
            .get(id)
            .cloned()
            .unwrap_or_else(|| coven_home.join("familiars").join(id))
            .join("IDENTITY.md");
        if !identity.is_file() {
            continue;
        }
        let text = match std::fs::read_to_string(&identity) {
            Ok(text) => text,
            Err(error) => {
                errors.push(format!("{id} IDENTITY.md could not be read: {error}"));
                continue;
            }
        };
        let name = &orders[order].name;
        for line in IDENTITY_ORDER.captures_iter(&text) {
            let value = line[1].trim();
            if value != name
                && !value
                    .strip_prefix(name.as_str())
                    .is_some_and(|suffix| suffix.starts_with(" (") && suffix.ends_with(')'))
            {
                errors.push(format!("{id} IDENTITY.md Order line does not name {name}"));
            }
        }
    }

    if !errors.is_empty() {
        return OrdersStatus::Invalid(errors);
    }
    OrdersStatus::Valid(OrdersSummary {
        orders: orders.len(),
        familiars: familiar_order.len(),
        roles: role_count,
        members,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const REGISTRY: &str = r#"
schema = "opencoven.familiar_orders.v1"

[[order]]
key = "supreme"
name = "Supreme"
emblem = "crown"
verb = "decides"
purpose = "Holds the coven's final word."
min_familiars = 1
max_familiars = 1
[[order.role]]
key = "sovereign"
name = "Sovereign"
purpose = "Decides."

[[order]]
key = "builder"
name = "Builders"
emblem = "hammer"
verb = "builds"
purpose = "Makes things."
min_familiars = 0
max_familiars = 0
[[order.role]]
key = "implementer"
name = "Implementer"
purpose = "Writes the code."
[[order.role]]
key = "reviewer"
name = "Reviewer"
purpose = "Reads the code."

[[order]]
key = "guardian"
name = "Guardians"
emblem = "shield"
verb = "guards"
purpose = "Keeps watch."
min_familiars = 0
max_familiars = 0
[[order.role]]
key = "warden"
name = "Warden"
purpose = "Watches."
"#;

    /// A valid canon: nova (supreme), cody (builder), salem (guardian).
    struct Canon {
        dir: tempfile::TempDir,
    }

    impl Canon {
        fn new() -> Self {
            let canon = Self {
                dir: tempfile::tempdir().expect("tempdir"),
            };
            canon.write("orders.toml", REGISTRY);
            canon.roster(&[
                ("nova", Some("supreme")),
                ("cody", Some("builder")),
                ("salem", Some("guardian")),
            ]);
            canon.role("nova", "crown", "nova", "supreme", "sovereign");
            canon.role("cody", "build", "cody", "builder", "implementer");
            canon.role("cody", "review", "cody", "builder", "reviewer");
            canon.role("salem", "watch", "salem", "guardian", "warden");
            canon.write(
                "familiars/cody/IDENTITY.md",
                "# Cody\n\n- **Order:** Builders (hammer)\n",
            );
            canon
        }

        fn home(&self) -> &Path {
            self.dir.path()
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.home().join(relative);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, contents).expect("write");
        }

        fn roster(&self, familiars: &[(&str, Option<&str>)]) {
            let mut text = String::new();
            for (id, order) in familiars {
                text.push_str(&format!("[[familiar]]\nid = \"{id}\"\nname = \"{id}\"\n"));
                if let Some(order) = order {
                    text.push_str(&format!("order = \"{order}\"\n"));
                }
                text.push('\n');
            }
            self.write("familiars.toml", &text);
        }

        fn role(&self, familiar: &str, role: &str, declared: &str, order: &str, order_role: &str) {
            self.write(
                &format!("roles/familiars/{familiar}/{role}/ROLE.md"),
                &format!(
                    "---\nname: {role}\nfamiliar: {declared}\norder: {order}\norder_role: \"{order_role}\"\n---\n\n# {role}\n"
                ),
            );
        }
    }

    fn errors(status: OrdersStatus) -> Vec<String> {
        match status {
            OrdersStatus::Invalid(errors) => errors,
            other => panic!("expected orders_invalid, got {other:?}"),
        }
    }

    fn assert_refused(status: OrdersStatus, needle: &str) {
        let errors = errors(status);
        assert!(
            errors.iter().any(|error| error.contains(needle)),
            "expected an error containing {needle:?}, got {errors:?}"
        );
    }

    #[test]
    fn valid_canon_reports_counts_in_registry_order() {
        let canon = Canon::new();
        assert_eq!(
            check(canon.home()),
            OrdersStatus::Valid(OrdersSummary {
                orders: 3,
                familiars: 3,
                roles: 4,
                members: vec![
                    ("supreme".to_string(), 1),
                    ("builder".to_string(), 1),
                    ("guardian".to_string(), 1),
                ],
            })
        );
    }

    #[test]
    fn missing_registry_is_not_installed() {
        let canon = Canon::new();
        fs::remove_file(canon.home().join("orders.toml")).expect("remove");
        assert_eq!(check(canon.home()), OrdersStatus::NotInstalled);
    }

    #[test]
    fn check_writes_nothing() {
        let canon = Canon::new();
        let snapshot = |home: &Path| {
            let mut files = Vec::new();
            for entry in walk(home) {
                files.push((entry.clone(), fs::read(&entry).expect("read")));
            }
            files
        };
        let before = snapshot(canon.home());
        let _ = check(canon.home());
        assert_eq!(before, snapshot(canon.home()));
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }

    // The five negative controls from the canon bundle README.

    #[test]
    fn refuses_a_second_supreme_member() {
        let canon = Canon::new();
        canon.roster(&[
            ("nova", Some("supreme")),
            ("cody", Some("supreme")),
            ("salem", Some("guardian")),
        ]);
        // cody's roles now sit in the wrong order too; the cardinality error is the control.
        assert_refused(check(canon.home()), "order supreme holds 2 familiar(s)");
    }

    #[test]
    fn refuses_an_order_role_from_another_order() {
        let canon = Canon::new();
        canon.role("cody", "build", "cody", "builder", "warden");
        assert_refused(
            check(canon.home()),
            "cody:build order_role \"warden\" is not in builder (implementer, reviewer)",
        );
    }

    #[test]
    fn refuses_a_role_order_that_differs_from_its_familiar() {
        let canon = Canon::new();
        canon.role("cody", "build", "cody", "guardian", "warden");
        assert_refused(
            check(canon.home()),
            "cody:build order is \"guardian\", but cody belongs to \"builder\"",
        );
    }

    #[test]
    fn refuses_a_familiar_without_an_order() {
        let canon = Canon::new();
        canon.roster(&[
            ("nova", Some("supreme")),
            ("cody", None),
            ("salem", Some("guardian")),
        ]);
        assert_refused(check(canon.home()), "familiar cody declares no order");
    }

    #[test]
    fn refuses_an_unknown_order() {
        let canon = Canon::new();
        canon.roster(&[
            ("nova", Some("supreme")),
            ("cody", Some("wizard")),
            ("salem", Some("guardian")),
        ]);
        assert_refused(
            check(canon.home()),
            "familiar cody order \"wizard\" is not a known order",
        );
    }

    // Further rule coverage.

    #[test]
    fn refuses_a_wrong_schema_and_a_loose_supreme() {
        let canon = Canon::new();
        canon.write(
            "orders.toml",
            &REGISTRY
                .replace(SCHEMA, "opencoven.familiar_orders.v0")
                .replacen("max_familiars = 1", "max_familiars = 2", 1),
        );
        let errors = errors(check(canon.home()));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("schema is \"opencoven.familiar_orders.v0\"")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("order supreme must hold exactly one familiar")),
            "{errors:?}"
        );
    }

    #[test]
    fn refuses_bad_and_duplicate_keys() {
        let canon = Canon::new();
        let registry = format!(
            "{REGISTRY}\n[[order]]\nkey = \"Bad-Key\"\n\n[[order]]\nkey = \"builder\"\nname = \"B\"\nemblem = \"e\"\nverb = \"v\"\npurpose = \"p\"\nmin_familiars = 0\nmax_familiars = 0\n[[order.role]]\nkey = \"x\"\nname = \"X\"\npurpose = \"x\"\n[[order.role]]\nkey = \"x\"\nname = \"X\"\npurpose = \"x\"\n"
        );
        canon.write("orders.toml", &registry);
        let errors = errors(check(canon.home()));
        assert!(
            errors.iter().any(|e| e == "order[3] bad key \"Bad-Key\""),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e == "order builder declared twice"),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e == "order builder role x declared twice"),
            "{errors:?}"
        );
    }

    #[test]
    fn refuses_inverted_cardinality() {
        let canon = Canon::new();
        canon.write(
            "orders.toml",
            &REGISTRY.replacen(
                "min_familiars = 0\nmax_familiars = 0",
                "min_familiars = 3\nmax_familiars = 2",
                1,
            ),
        );
        assert_refused(
            check(canon.home()),
            "order builder bad cardinality min=3 max=2",
        );
    }

    #[test]
    fn refuses_role_frontmatter_that_is_missing_or_repeated() {
        let canon = Canon::new();
        canon.write("roles/familiars/cody/build/ROLE.md", "# no frontmatter\n");
        canon.write(
            "roles/familiars/salem/watch/ROLE.md",
            "---\nfamiliar: salem\norder: guardian\norder: guardian\norder_role: warden\n---\n",
        );
        canon.write(
            "roles/familiars/nova/crown/ROLE.md",
            "---\nfamiliar: cody\norder: supreme\norder_role: sovereign\n---\n",
        );
        let errors = errors(check(canon.home()));
        assert!(
            errors.iter().any(|e| e == "cody:build has no frontmatter"),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e == "salem:watch must declare order exactly once (found 2)"),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e == "nova:crown familiar is \"cody\", expected \"nova\""),
            "{errors:?}"
        );
    }

    #[test]
    fn refuses_an_identity_order_line_naming_another_order() {
        let canon = Canon::new();
        canon.write("familiars/cody/IDENTITY.md", "- **Order:** Guardians\n");
        assert_refused(
            check(canon.home()),
            "cody IDENTITY.md Order line does not name Builders",
        );
    }

    #[test]
    fn reads_identity_from_a_declared_workspace() {
        let canon = Canon::new();
        let workspace = canon.home().join("elsewhere/cody");
        canon.write("elsewhere/cody/IDENTITY.md", "- **Order:** Guardians\n");
        canon.write(
            "familiars.toml",
            &format!(
                "[[familiar]]\nid = \"nova\"\norder = \"supreme\"\n\n[[familiar]]\nid = \"cody\"\norder = \"builder\"\nworkspace = \"{}\"\n\n[[familiar]]\nid = \"salem\"\norder = \"guardian\"\n",
                workspace.to_string_lossy().replace('\\', "/")
            ),
        );
        assert_refused(
            check(canon.home()),
            "cody IDENTITY.md Order line does not name Builders",
        );
    }

    #[test]
    fn blank_duplicate_frontmatter_keys_still_count() {
        let canon = Canon::new();
        for field in ["familiar", "order", "order_role"] {
            canon.write(
                "roles/familiars/cody/build/ROLE.md",
                &format!(
                    "---\nfamiliar: cody\norder: builder\norder_role: implementer\n{field}:\n---\n"
                ),
            );
            assert_refused(
                check(canon.home()),
                &format!("must declare {field} exactly once (found 2)"),
            );
        }
    }

    #[test]
    fn an_empty_identity_order_cannot_borrow_the_next_line() {
        let canon = Canon::new();
        for text in ["- **Order:**\n", "- **Order:**\r\nBuilders\r\n"] {
            canon.write("familiars/cody/IDENTITY.md", text);
            assert_refused(
                check(canon.home()),
                "cody IDENTITY.md Order line does not name Builders",
            );
        }
    }

    #[test]
    fn refuses_a_canonical_role_without_a_roster_entry() {
        let canon = Canon::new();
        canon.role("unknown", "build", "unknown", "builder", "implementer");
        assert_refused(
            check(canon.home()),
            "unknown:build has no familiar in the roster",
        );
    }

    #[test]
    fn refuses_duplicate_membership_in_different_orders() {
        let canon = Canon::new();
        canon.roster(&[
            ("nova", Some("supreme")),
            ("cody", Some("guardian")),
            ("cody", Some("builder")),
            ("salem", Some("guardian")),
        ]);
        assert_refused(check(canon.home()), "familiar cody declared twice");
    }

    #[test]
    fn refuses_a_longer_identity_name_with_the_expected_prefix() {
        let canon = Canon::new();
        canon.write("familiars/cody/IDENTITY.md", "- **Order:** BuildersExtra\n");
        assert_refused(
            check(canon.home()),
            "cody IDENTITY.md Order line does not name Builders",
        );
    }

    #[test]
    fn unparseable_registry_is_invalid_not_absent() {
        let canon = Canon::new();
        canon.write("orders.toml", "schema = [unterminated");
        assert_refused(check(canon.home()), "orders.toml is not valid TOML");
    }

    #[test]
    fn key_shape_matches_the_reference_pattern() {
        for good in ["a", "supreme", "order_role", "a1_b2", "x9"] {
            assert!(is_key(good), "{good}");
        }
        for bad in ["", "1a", "_a", "a_", "a__b", "A", "a-b", "a b"] {
            assert!(!is_key(bad), "{bad}");
        }
    }
}
