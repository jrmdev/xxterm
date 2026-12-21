//! Session sidebar grouping and native persistence of collapsed group IDs.
use crate::session_store::{Session, SessionStore};
use std::collections::{BTreeSet, HashMap};

pub(crate) const COLLAPSED_KEY: &str = "native_session_group_collapsed_ids";

pub struct GroupView<'a> {
    pub id: i64,
    pub name: String,
    pub sessions: Vec<&'a Session>,
}

/// Match the reference: ungrouped sessions first, followed by groups in the
/// order their first session occurs; empty groups do not produce sidebar rows.
pub fn group(sessions: &[Session]) -> (Vec<&Session>, Vec<GroupView<'_>>) {
    let mut ungrouped = Vec::new();
    let mut groups: Vec<GroupView<'_>> = Vec::new();
    let mut indices = HashMap::new();
    for session in sessions {
        if let Some(id) = session.group_id {
            let index = *indices.entry(id).or_insert_with(|| {
                let index = groups.len();
                groups.push(GroupView {
                    id,
                    name: session
                        .group_name
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("Group {id}")),
                    sessions: Vec::new(),
                });
                index
            });
            groups[index].sessions.push(session);
        } else {
            ungrouped.push(session);
        }
    }
    (ungrouped, groups)
}

pub fn load_collapsed(store: &SessionStore) -> Result<BTreeSet<i64>, String> {
    match store.get_setting(COLLAPSED_KEY)? {
        Some(raw) => serde_json::from_str(&raw)
            .map_err(|error| format!("Invalid saved group collapse state: {error}")),
        None => Ok(BTreeSet::new()),
    }
}

pub fn save_collapsed(store: &SessionStore, groups: &BTreeSet<i64>) -> Result<(), String> {
    let encoded = serde_json::to_string(groups).map_err(|error| error.to_string())?;
    store.set_setting(COLLAPSED_KEY, &encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_store::{CreateSessionInput, UpdateSessionInput};

    fn session(store: &SessionStore, name: &str, group_id: Option<i64>) -> Session {
        store
            .create_session(CreateSessionInput {
                name: name.into(),
                host: "example".into(),
                port: 22,
                username: "user".into(),
                auth_method: "agent".into(),
                agent_forwarding: false,
                private_key_path: None,
                jump_host_session_id: None,
                startup_command: None,
                group_id,
            })
            .unwrap()
    }
    #[test]
    fn groups_follow_session_order_and_ignore_empty_groups() {
        let store = SessionStore::in_memory().unwrap();
        let first = store.create_group("First".into()).unwrap();
        let second = store.create_group("Second".into()).unwrap();
        store.create_group("Empty".into()).unwrap();
        session(&store, "alpha", Some(second.id));
        session(&store, "beta", None);
        session(&store, "gamma", Some(first.id));
        session(&store, "zeta", Some(second.id));
        let sessions = store.list_sessions().unwrap();
        let (ungrouped, groups) = group(&sessions);
        assert_eq!(
            ungrouped
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["beta"]
        );
        assert_eq!(
            groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
            ["Second", "First"]
        );
        assert_eq!(
            groups[0]
                .sessions
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
    }
    #[test]
    fn collapsed_state_round_trips_and_invalid_data_is_not_overwritten() {
        let store = SessionStore::in_memory().unwrap();
        let collapsed = BTreeSet::from([7, 42]);
        save_collapsed(&store, &collapsed).unwrap();
        assert_eq!(load_collapsed(&store).unwrap(), collapsed);
        store.set_setting(COLLAPSED_KEY, "broken").unwrap();
        assert!(load_collapsed(&store).is_err());
        assert_eq!(
            store.get_setting(COLLAPSED_KEY).unwrap().as_deref(),
            Some("broken")
        );
    }

    #[test]
    fn moving_and_removing_sessions_refreshes_group_membership() {
        let store = SessionStore::in_memory().unwrap();
        let original = store.create_group("Original".into()).unwrap();
        let target = store.create_group("Target".into()).unwrap();
        let one = session(&store, "one", Some(original.id));
        let two = session(&store, "two", Some(original.id));
        store
            .update_session(
                one.id,
                UpdateSessionInput {
                    name: None,
                    host: None,
                    port: None,
                    username: None,
                    auth_method: None,
                    agent_forwarding: None,
                    private_key_path: None,
                    jump_host_session_id: None,
                    startup_command: None,
                    group_id: Some(target.id),
                },
            )
            .unwrap();
        let all = store.list_sessions().unwrap();
        let (_, groups) = group(&all);
        assert_eq!(
            groups
                .iter()
                .map(|g| (g.id, g.sessions.len()))
                .collect::<Vec<_>>(),
            [(target.id, 1), (original.id, 1)]
        );
        store.delete_session(two.id).unwrap();
        assert!(!store
            .list_groups()
            .unwrap()
            .iter()
            .any(|g| g.id == original.id));
        assert!(store
            .list_groups()
            .unwrap()
            .iter()
            .any(|g| g.id == target.id));
    }
}
