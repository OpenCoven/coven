//! Staged enrollment. Use the same roster lock, writer and Doctor rules as
//! the CLI. A visual profile is never evidence of a roster assignment.
use super::*;
use crate::familiar_orders::{self as doctor, OrdersStatus};
use std::sync::LazyLock;
use toml_edit::DocumentMut;

static STARTER: LazyLock<String> = LazyLock::new(|| {
    let mut text = format!("schema = {:?}\nversion = 1\n", doctor::SCHEMA);
    for (key, emblem, verb, roles) in [
        ("supreme", "Crown", "Orchestrate", "orchestrator architect"),
        (
            "builder",
            "Cat",
            "Act",
            "implementer debugger build_reviewer operator",
        ),
        (
            "weaver",
            "Spider",
            "Seek",
            "researcher librarian synthesizer",
        ),
        ("examiner", "Owl", "Discern", "analyst verifier critic"),
        ("muse", "Rabbit", "Craft", "art_director designer producer"),
        ("sentinel", "Bat", "Guard", "watcher auditor gatekeeper"),
        (
            "strategist",
            "Fox",
            "Guide",
            "navigator planner coordinator",
        ),
        ("herald", "Raven", "Connect", "writer voice liaison teacher"),
        (
            "keeper",
            "Moth",
            "Remember",
            "archivist retrospector chronicler",
        ),
    ] {
        let n = u8::from(key == "supreme");
        let name = format!("The {}{}", key[..1].to_uppercase(), &key[1..]);
        text.push_str(&format!("\n[[order]]\nkey = {key:?}\nname = {name:?}\nemblem = {emblem:?}\nverb = {verb:?}\npurpose = \"{verb} for the Coven\"\nmin_familiars = {n}\nmax_familiars = {n}\n"));
        for role in roles.split_whitespace() {
            let label = role.replace('_', " ");
            text.push_str(&format!("\n[[order.role]]\nkey = {role:?}\nname = {label:?}\npurpose = \"Serve as {label} in {name}\"\n"));
        }
    }
    text
});

pub(super) fn registry(home: &Path) -> Result<Option<String>, CreateError> {
    let path = doctor::registry_path(home);
    let target = roster_target(&path)?;
    read_optional(&target)?
        .map(|v| {
            String::from_utf8(v)
                .context("orders.toml is not UTF-8")
                .map_err(Into::into)
        })
        .transpose()
}

pub(super) fn validate(
    home: &Path,
    installed: Option<&str>,
    candidate: &str,
) -> Result<(), CreateError> {
    match doctor::check_candidate(home, installed.unwrap_or(&STARTER), Some(candidate)) {
        OrdersStatus::Valid(_) => Ok(()),
        OrdersStatus::Invalid(errors) => Err(CreateError::RosterInvalid(
            errors.into_iter().next().unwrap_or_default(),
        )),
        OrdersStatus::NotInstalled => {
            Err(CreateError::RosterInvalid("Missing Orders registry".into()))
        }
    }
}

fn stale() -> CreateError {
    CreateError::RosterChanged("Roster or Orders changed. Reload before saving.".into())
}

// A new registry is published last, without replacing an existing file. If
// publication fails the roster is still usable and onboarding can resume.
pub(super) fn commit(
    home: &Path,
    target: &Path,
    before: Option<&[u8]>,
    installed: Option<&str>,
    after: &str,
    enroll: bool,
) -> Result<(), CreateError> {
    let roster = home.join(cockpit_sources::FAMILIARS_CONFIG_FILE);
    let path = doctor::registry_path(home);
    let pending = if enroll && installed.is_none() {
        let mut file = tempfile::NamedTempFile::new_in(home).context("Cannot stage orders.toml")?;
        file.write_all(STARTER.as_bytes())
            .context("Cannot stage Orders")?;
        crate::durable_fs::sync_file(file.as_file())?;
        Some(file)
    } else {
        None
    };
    if registry(home)?.as_deref() != installed
        || roster_target(&roster)? != target
        || read_optional(target)?.as_deref() != before
    {
        return Err(stale());
    }
    if before != Some(after.as_bytes()) {
        commit_roster(&roster, target, before, after.as_bytes())?;
    }
    if let Some(file) = pending {
        file.persist_noclobber(&path)
            .context("Roster saved. Reload to finish Orders setup.")?;
        crate::durable_fs::sync_parent(&path)?;
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Member {
    pub id: String,
    pub order: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Plan {
    target: PathBuf,
    before: Option<Vec<u8>>,
    installed: Option<String>,
    pub members: Vec<Member>,
    pub keys: Vec<String>,
    pub valid: bool,
}
impl Plan {
    pub(crate) fn load(home: &Path) -> anyhow::Result<Self> {
        let target = roster_target(&home.join(cockpit_sources::FAMILIARS_CONFIG_FILE))?;
        let before = read_optional(&target)?;
        let raw = std::str::from_utf8(before.as_deref().unwrap_or_default())?;
        let entries = cockpit_sources::parse_familiar_entries(raw)
            .context("Check familiars.toml with coven doctor")?;
        let doc = raw
            .parse::<DocumentMut>()
            .context("Invalid familiars.toml")?;
        let tables = doc.get("familiar").and_then(|v| v.as_array_of_tables());
        anyhow::ensure!(
            entries.len() == tables.map_or(0, |t| t.len()),
            "Use [[familiar]] tables in familiars.toml"
        );
        let mut members = Vec::new();
        let mut ids = std::collections::HashSet::new();
        for (entry, row) in entries
            .into_iter()
            .zip(tables.into_iter().flat_map(|t| t.iter()))
        {
            anyhow::ensure!(
                !entry.id.is_empty()
                    && !entry.id.chars().any(char::is_control)
                    && ids.insert(entry.id.clone()),
                "Check duplicate or invalid familiar IDs"
            );
            let order = row
                .get("order")
                .map(|v| v.as_str().context("Order must be a string"))
                .transpose()?
                .map(String::from);
            members.push(Member {
                id: entry.id,
                order,
            });
        }
        let installed = registry(home)?;
        let catalog = installed
            .as_deref()
            .unwrap_or(&STARTER)
            .parse::<toml::Table>()
            .context("Check orders.toml with coven doctor")?;
        let mut keys = Vec::new();
        for row in catalog
            .get("order")
            .and_then(|v| v.as_array())
            .context("Expected [[order]] in orders.toml")?
        {
            let key = row
                .get("key")
                .and_then(|v| v.as_str())
                .filter(|k| doctor::is_key(k))
                .context("Invalid Order key")?;
            anyhow::ensure!(!keys.iter().any(|k| k == key), "Duplicate Order key");
            keys.push(key.to_owned());
        }
        anyhow::ensure!(
            keys.iter().any(|k| k == "supreme"),
            "Registry must include supreme"
        );
        let valid = installed.is_some() && validate(home, installed.as_deref(), raw).is_ok();
        Ok(Self {
            target,
            before,
            installed,
            members,
            keys,
            valid,
        })
    }
    pub(crate) fn installing(&self) -> bool {
        self.installed.is_none()
    }
    pub(super) fn ensure_current(
        &self,
        target: &Path,
        before: Option<&[u8]>,
        installed: Option<&str>,
    ) -> Result<(), CreateError> {
        if self.target != target
            || self.before.as_deref() != before
            || self.installed.as_deref() != installed
        {
            return Err(stale());
        }
        Ok(())
    }
    pub(crate) fn save(&self, home: &Path, name: &str) -> anyhow::Result<Self> {
        if self.members.is_empty() {
            create_checked(
                home,
                &CreateRequest {
                    display_name: name.into(),
                    order: Some("supreme".into()),
                    ..Default::default()
                },
                Some(self),
            )?;
        } else {
            let _lock = RosterLock::acquire(home)?;
            let raw = std::str::from_utf8(self.before.as_deref().context("Missing roster")?)?;
            let mut doc = raw.parse::<DocumentMut>()?;
            let rows = doc
                .get_mut("familiar")
                .and_then(|v| v.as_array_of_tables_mut())
                .context("Missing familiar tables")?;
            anyhow::ensure!(rows.len() == self.members.len(), "Roster changed");
            for (member, row) in self.members.iter().zip(rows.iter_mut()) {
                anyhow::ensure!(
                    row.get("id").and_then(|v| v.as_str()) == Some(&member.id),
                    "Familiar changed"
                );
                let key = member.order.as_deref().context("Assign every familiar")?;
                if row.get("order").and_then(|v| v.as_str()) != Some(key) {
                    let mut value = toml_edit::Value::from(key);
                    if let Some(old) = row.get("order").and_then(|v| v.as_value()) {
                        *value.decor_mut() = old.decor().clone();
                    }
                    row["order"] = toml_edit::Item::Value(value);
                }
            }
            let after = doc.to_string();
            validate(home, self.installed.as_deref(), &after)?;
            commit(
                home,
                &self.target,
                self.before.as_deref(),
                self.installed.as_deref(),
                &after,
                true,
            )?;
        }
        let verified = Self::load(home)?;
        anyhow::ensure!(verified.valid, "Check saved roster with coven doctor");
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_coven_starts_with_one_supreme_and_enforces_new_membership() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let plan = Plan::load(home).unwrap();
        assert!(plan.installing() && plan.members.is_empty());
        let registry = doctor::registry_path(home);
        assert!(!registry.exists());
        let saved = plan.save(home, "Astra").unwrap();
        assert!(saved.valid);
        assert_eq!(saved.keys.len(), 9);
        assert_eq!(saved.members[0].order.as_deref(), Some("supreme"));
        assert!(home
            .join("workspaces/familiars/astra/IDENTITY.md")
            .is_file());
        let mut request = CreateRequest {
            display_name: "Grove".into(),
            ..Default::default()
        };
        assert!(create(home, &request).is_err());
        for key in ["unknown", "supreme", "builder\n"] {
            request.order = Some(key.into());
            assert!(create(home, &request).is_err());
            assert!(!home.join("workspaces/familiars/grove").exists());
        }
        request.order = Some("weaver".into());
        create(home, &request).unwrap();
        assert!(matches!(doctor::check(home),OrdersStatus::Valid(s) if s.familiars==2));
        assert!(plan.save(home, "Second").is_err());
    }

    #[test]
    fn existing_coven_preserves_custom_orders_and_refuses_external_edits() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let roster = home.join("familiars.toml");
        let registry = doctor::registry_path(home);
        let custom = STARTER.replace("key = \"builder\"", "key = \"scout\"");
        fs::write(&registry, &custom).unwrap();
        let original="# local\n[[familiar]]\nid = 'a'\norder = 'supreme'\n[[familiar]]\nid = 'b'\ncustom = 1\norder = 'unknown' # keep\n";
        fs::write(&roster, original).unwrap();
        let mut p = Plan::load(home).unwrap();
        assert!(!p.valid);
        assert!(p.save(home, "").is_err());
        p.members[1].order = Some("scout".into());
        fs::write(&registry, format!("{custom}\n")).unwrap();
        assert!(p.save(home, "").is_err());
        assert_eq!(fs::read_to_string(&roster).unwrap(), original);
        fs::write(&registry, &custom).unwrap();
        fs::write(&roster, format!("{original}# changed\n")).unwrap();
        assert!(p.save(home, "").is_err());
        fs::write(&roster, original).unwrap();
        assert!(p.save(home, "").unwrap().valid);
        assert_eq!(fs::read_to_string(registry).unwrap(), custom);
        assert_eq!(
            fs::read_to_string(roster).unwrap(),
            original.replace("'unknown'", "\"scout\"")
        );
    }

    #[test]
    fn invalid_ids_conflicts_and_role_mismatches_do_not_publish() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let roster = home.join("familiars.toml");
        for invalid in [
            "broken [",
            "[[familiar]]\nid='a'\n[[familiar]]\nid='a'",
            "[[familiar]]\nid='a'\norder=23",
        ] {
            fs::write(&roster, invalid).unwrap();
            assert!(Plan::load(home).is_err());
        }
        let original = "[[familiar]]\nid='a'\n";
        fs::write(&roster, original).unwrap();
        let mut plan = Plan::load(home).unwrap();
        let root = home.join("familiars/a");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("IDENTITY.md"), "- **Order:** The Builder").unwrap();
        plan.members[0].order = Some("supreme".into());
        assert!(plan.save(home, "").is_err());
        assert!(!doctor::registry_path(home).exists());
        assert_eq!(fs::read_to_string(&roster).unwrap(), original);
    }
}
