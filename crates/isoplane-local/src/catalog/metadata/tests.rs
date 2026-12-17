use super::*;
use isoplane_contracts::{identity::RuntimeVersion, lifecycle::SettingsDigest};
use isoplane_providers::application_metadata_source::{LookupError, RouteKey};

#[tokio::test]
async fn only_the_bound_attempt_may_publish_and_identical_replay_is_idempotent() {
    let revision = Revision::new("app", "new");
    let settings =
        SettingsSnapshot::freeze("owner", revision.clone(), Default::default(), vec![]).unwrap();
    let runtime = RuntimeVersion::SharedRuntime {
        sdk_version: "1.0".into(),
    };
    let condition = PublicationCondition {
        revision: revision.clone(),
        runtime: runtime.clone(),
        settings: settings.epoch(),
        record_version: 4,
        bundle: [2; 32],
        baseline: Some([4; 32]),
        initialization: [6; 32],
    };
    let reference = TemplateReference {
        revision: revision.clone(),
        runtime,
        manifest_sha256: [9; 32],
        settings: SettingsDigest(settings.epoch().0),
        scope: TemplateScope::Session,
    };
    let policy = toml::from_str("name='app'").unwrap();
    let catalog = LocalApplicationCatalog::production(
        "owner".into(),
        policy,
        condition.clone(),
        settings,
        TemplateScope::Session,
    )
    .unwrap();
    let route = RouteKey::authority("app.test");
    assert!(matches!(
        catalog.resolve(&route).await,
        Err(LookupError::Denied)
    ));
    assert!(matches!(catalog.selected().await, Err(LookupError::Denied)));
    assert!(matches!(
        catalog.preparation(&Revision::new("app", "old")).await,
        Err(RecordError::Denied)
    ));
    let permissions = super::super::RoutePublication::new().catalog();
    assert!(matches!(
        permissions.preparation(&revision).await,
        Err(RecordError::Denied)
    ));
    assert!(matches!(
        permissions.selected().await,
        Err(LookupError::Denied)
    ));
    assert!(matches!(
        permissions
            .commit_template(condition.clone(), reference.clone())
            .await,
        Err(RecordError::Denied)
    ));
    let snapshot = catalog.preparation(&revision).await.unwrap();
    assert_eq!(snapshot.settings.epoch(), condition.settings);
    assert!(snapshot.descriptor.template.is_none());
    let mut changed = condition.clone();
    changed.record_version += 1;
    assert_eq!(
        catalog.commit_template(changed, reference.clone()).await,
        Err(RecordError::Stale)
    );
    let mut changed = condition.clone();
    changed.bundle[0] ^= 1;
    assert_eq!(
        catalog.commit_template(changed, reference.clone()).await,
        Err(RecordError::Stale)
    );
    let mut wrong = reference.clone();
    wrong.scope = TemplateScope::Installation;
    assert_eq!(
        catalog.commit_template(condition.clone(), wrong).await,
        Err(RecordError::Denied)
    );
    let mut rival = reference.clone();
    rival.manifest_sha256[0] ^= 1;
    let (first, other) = tokio::join!(
        catalog.commit_template(condition.clone(), reference.clone()),
        catalog.commit_template(condition.clone(), rival.clone()),
    );
    assert!(matches!(
        (first, other),
        (Err(RecordError::Stale), Ok(())) | (Ok(()), Err(RecordError::Stale))
    ));
    let winner = catalog.describe(&revision).await.unwrap().template.unwrap();
    let loser = if winner == reference {
        rival
    } else {
        reference
    };
    catalog
        .commit_template(condition.clone(), winner.clone())
        .await
        .unwrap();
    assert_eq!(
        catalog.commit_template(condition, loser.clone()).await,
        Err(RecordError::Stale)
    );
    assert!(matches!(
        catalog.host_grant(&revision, &loser).await,
        Err(RecordError::Stale)
    ));
    assert!(matches!(
        catalog.preparation(&revision).await,
        Err(RecordError::Stale)
    ));
    catalog
        .host_grant(&revision, &winner)
        .await
        .unwrap()
        .verify("owner", &winner)
        .unwrap();
}
