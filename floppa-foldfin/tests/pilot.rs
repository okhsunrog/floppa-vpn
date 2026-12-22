#![cfg(feature = "node")]
#[path = "../../floppa-core/tests/support/mod.rs"]
mod database;

use floppa_core::{DbPool, foldfin};

const PILOT: &str = include_str!("../deploy/admin-pilot.sql");

#[sqlx::test(migrations = "../migrations")]
async fn pilot_requires_private_admin_and_only_enables_that_plan(pool: DbPool) {
    let (user, _) = database::seed(&pool, 2).await;
    let (_, session) = database::device(&pool, user, "pilot").await;
    let session = session.parse().unwrap();
    let old = foldfin::issue(&pool, user, session, false).await.unwrap();

    // A missing or publicly available admin plan must leave existing access intact.
    assert!(sqlx::query(PILOT).execute(&pool).await.is_err());
    let admin: i32 = sqlx::query_scalar(
        "INSERT INTO plans(name, display_name, is_public) VALUES ('admin', 'Admin', true) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(sqlx::query(PILOT).execute(&pool).await.is_err());
    assert!(
        foldfin::list(&pool, user).await.unwrap()[0]
            .revoked_at
            .is_none()
    );

    sqlx::query("UPDATE plans SET is_public=false WHERE id=$1")
        .bind(admin)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(PILOT).execute(&pool).await.unwrap();
    let enabled: Vec<i32> = sqlx::query_scalar("SELECT id FROM plans WHERE foldfin_enabled")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(enabled, [admin]);
    assert!(
        foldfin::list(&pool, user).await.unwrap()[0]
            .revoked_at
            .is_some()
    );
    assert!(matches!(
        foldfin::issue_with_token(&pool, user, session, false, old.config["token"].as_str()).await,
        Err(foldfin::Error::Unavailable)
    ));

    // A subscription grants access independently of the user's admin role.
    sqlx::query("INSERT INTO plan_regions(plan_id, region_id) VALUES ($1, 'singapore')")
        .bind(admin)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE subscriptions SET plan_id=$1 WHERE user_id=$2 AND is_current")
        .bind(admin)
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let issued = foldfin::issue(&pool, user, session, false).await.unwrap();
    assert_ne!(issued.config["token"], old.config["token"]);
    sqlx::query(PILOT).execute(&pool).await.unwrap();
    let refreshed =
        foldfin::issue_with_token(&pool, user, session, false, issued.config["token"].as_str())
            .await
            .unwrap();
    assert_eq!(refreshed.revision, issued.revision);
    assert_eq!(refreshed.config, issued.config);
}
