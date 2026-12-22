use super::super::{normalized, RoutePublication};
use super::*;
use isoplane_contracts::identity::CodeTier;

impl RoutePublication {
    pub fn with_application_limit(limit: usize) -> Self {
        Self {
            routes: Arc::new(RouteTable {
                max_applications: Some(limit),
                ..Default::default()
            }),
            role: std::marker::PhantomData,
        }
    }
    fn published(&self, host: &str) -> Option<Arc<PublishedRoute>> {
        self.routes
            .table
            .read()
            .live
            .hosts
            .get(RouteKey::authority(host).host()?)
            .map(|set| set.route.clone())
    }
    fn is_pending(&self, app: &str) -> bool {
        self.routes.table.read().pending.contains_key(app)
    }
}

fn target(app: &str, version: &str) -> RegistrationTarget {
    isoplane_contracts::identity::RegistrationAuthority::issue(
        "owner".into(),
        isoplane_contracts::identity::Revision::new(app, version),
    )
    .unwrap()
    .publish(CodeTier::Fast, || Some(std::sync::Arc::new(())))
}

#[test]
fn staged_applications_count_once_until_their_last_route_is_rolled_back() {
    let table = RoutePublication::with_application_limit(1);
    let hosts = vec!["a.example".into(), "other.example".into()];
    table
        .routes
        .replace(target("a", "1").into(), normalized(&hosts).unwrap(), true)
        .unwrap();
    assert_eq!(
        table.insert(target("b", "1"), &["b.example".into()]),
        Err(RouteError::ApplicationLimit { limit: 1 })
    );
    table
        .routes
        .replace(target("a", "2").into(), normalized(&hosts).unwrap(), true)
        .unwrap();
    assert_eq!(
        table.routes.finish(
            "a",
            table.published("a.example").unwrap().target().id(),
            || SelectionDecision::Rejected
        ),
        Some(SelectionDecision::Rejected)
    );
    table
        .insert(target("b", "1"), &["b.example".into()])
        .unwrap();
}

#[test]
fn exact_hosts_route_to_independent_apps_and_accept_optional_ports() {
    let table = RoutePublication::new();
    table
        .insert(target("one", "a"), &["ONE.example".into(), "[::1]".into()])
        .unwrap();
    table
        .insert(target("two", "b"), &["two.example".into()])
        .unwrap();
    assert_eq!(
        table.published("one.example:8080").unwrap().revision().app,
        "one"
    );
    assert_eq!(table.published("[::1]:8080").unwrap().revision().app, "one");
    assert_eq!(
        table.published("two.example").unwrap().revision().app,
        "two"
    );
    for host in [
        "",
        "other.example",
        "one.example:invalid",
        "user@one.example",
        "https://one.example",
    ] {
        assert!(
            table.published(host).is_none(),
            "invalid or unknown host {host} must not route"
        );
    }
}

#[test]
fn failed_first_activation_restores_the_last_selected_routes() {
    let table = RoutePublication::new();
    table
        .insert(target("app", "old"), &["old.example".into()])
        .unwrap();
    let mut staged = vec![];
    for candidate in ["first", "second"] {
        let revision = target("app", candidate);
        staged.push(revision.id());
        table
            .routes
            .replace(
                revision.into(),
                normalized(&["new.example".into()]).unwrap(),
                true,
            )
            .unwrap();
    }
    assert!(table
        .insert(target("other", "v1"), &["old.example".into()])
        .is_err());
    assert!(table
        .routes
        .finish("app", staged[0], || panic!("late commit"))
        .is_none());
    let result = table
        .routes
        .finish("app", staged[1], || SelectionDecision::Rejected);
    assert_eq!(result, Some(SelectionDecision::Rejected));
    assert_eq!(
        table
            .published("old.example")
            .unwrap()
            .revision()
            .version
            .as_str(),
        "old"
    );
    assert!(table.published("new.example").is_none());
    assert!(!table.is_pending("app"));
}

#[test]
fn duplicate_host_refusal_preserves_the_complete_previous_table() {
    let table = RoutePublication::new();
    table
        .insert(target("one", "a"), &["one.example".into()])
        .unwrap();
    assert!(matches!(
        table.insert(target("two", "b"), &["ONE.example".into()]),
        Err(RouteError::DuplicateHost { .. })
    ));
    assert_eq!(
        table.published("one.example").unwrap().revision().app,
        "one"
    );
    table
        .insert(target("one", "c"), &["new.example".into()])
        .unwrap();
    assert!(table.published("one.example").is_none());
    assert_eq!(
        table
            .published("new.example")
            .unwrap()
            .revision()
            .version
            .as_str(),
        "c"
    );
}

#[test]
fn selection_and_acknowledgement_exclude_writers_without_blocking_lookup() {
    let routes = RoutePublication::new();
    let key = RouteKey::authority("app.local");
    routes
        .insert(target("app", "one"), &["app.local".into()])
        .unwrap();
    let candidate = target("app", "two");
    let generation = candidate.id();
    let table = &routes.routes;
    table
        .replace(candidate.into(), vec!["app.local".into()], true)
        .unwrap();
    let check = || {
        assert!(table.writer.try_lock().is_none());
        assert!(table.table.try_read().is_some());
    };
    let decision = table.decide(
        "app",
        generation,
        || {
            check();
            assert_eq!(
                table
                    .resolve(&key)
                    .1
                    .unwrap()
                    .identity()
                    .revision()
                    .version
                    .as_str(),
                "two"
            );
            SelectionDecision::Rejected
        },
        |decision| {
            check();
            assert_eq!(decision, SelectionDecision::Rejected);
            assert_eq!(
                table
                    .resolve(&key)
                    .1
                    .unwrap()
                    .identity()
                    .revision()
                    .version
                    .as_str(),
                "one"
            );
        },
    );
    assert_eq!(decision, Some(SelectionDecision::Rejected));
    assert!(table.writer.try_lock().is_some());
}

#[test]
fn a_late_decision_cannot_select_another_registration_of_the_same_version() {
    let routes = RoutePublication::new();
    let mut staged = vec![];
    for version in ["one", "two", "one"] {
        let candidate = target("a", version);
        staged.push(candidate.id());
        routes
            .routes
            .replace(
                candidate.into(),
                normalized(&["a.test".into()]).unwrap(),
                true,
            )
            .unwrap();
    }
    assert_eq!(
        routes
            .routes
            .finish("a", staged[0], || panic!("late commit")),
        None
    );
    assert!(routes.is_pending("a"));
    assert_eq!(
        routes
            .routes
            .finish("a", staged[2], || SelectionDecision::Selected),
        Some(SelectionDecision::Selected)
    );
    assert!(!routes.is_pending("a"));
}

#[tokio::test]
async fn an_existing_route_without_a_registration_pin_is_unavailable() {
    let publication = RoutePublication::new();
    let unavailable = isoplane_contracts::identity::RegistrationAuthority::issue(
        "owner".into(),
        isoplane_contracts::identity::Revision::new("app", "lost"),
    )
    .unwrap()
    .publish(CodeTier::Fast, || None);
    publication
        .insert(unavailable, &["app.local".into()])
        .unwrap();
    let catalog = publication.catalog(|_| {});
    assert!(matches!(
        catalog.resolve(&RouteKey::authority("unknown.local")).await,
        Err(LookupError::Unknown)
    ));
    assert!(matches!(
        catalog.resolve(&RouteKey::authority("app.local")).await,
        Err(LookupError::Unavailable)
    ));
}

#[tokio::test]
async fn replacement_allows_dispatched_work_and_delivery_to_release_the_old_selection_independently(
) {
    let routes = RoutePublication::new();
    let catalog = routes.catalog(|_| {});
    let key = RouteKey::authority("a.test");
    let hosts = ["a.test".to_string()];
    let lease = Arc::new(());
    let old = isoplane_contracts::identity::RegistrationAuthority::issue(
        "owner".into(),
        isoplane_contracts::identity::Revision::new("a", "old"),
    )
    .unwrap()
    .publish(CodeTier::Fast, {
        let lease = Arc::downgrade(&lease);
        move || Some(lease.upgrade()?)
    });
    routes.insert(old, &hosts).unwrap();
    let pending = catalog.resolve(&key).await.unwrap();
    routes.insert(target("a", "new"), &hosts).unwrap();
    let delivery = pending.retain();
    assert_eq!(pending.identity().revision().version.as_str(), "old");
    assert_eq!(
        catalog
            .resolve(&key)
            .await
            .unwrap()
            .identity()
            .revision()
            .version
            .as_str(),
        "new"
    );
    drop(pending);
    assert_eq!(Arc::strong_count(&lease), 2);
    drop(delivery);
    assert_eq!(Arc::strong_count(&lease), 1);
}
