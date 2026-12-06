//! Shared business logic used by both bot and admin.

use crate::error::{FloppaError, Result};
use crate::models::{
    Lang, LinkCodeKind, PeerSyncStatus, Protocol, SessionKind, SessionRecord, SubscriptionSource,
};
use crate::{Config, DbPool, TunnelInterfaceConfig, encrypt_private_key};
use chrono::{DateTime, Duration, Utc};
use ipnetwork::Ipv4Network;
use sqlx::{PgExecutor, PgTransaction};
use std::collections::HashSet;
use std::net::Ipv4Addr;
use tracing::warn;
use uuid::Uuid;

/// Result of user upsert operation.
#[derive(Debug)]
pub struct UpsertResult {
    pub id: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub photo_url: Option<String>,
    pub is_admin: bool,
    /// The trial subscription auto-granted on this call, if any.
    pub trial: Option<TrialGrant>,
}

/// A trial subscription that was just granted — what the user should be told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialGrant {
    pub plan_display_name: String,
    pub expires_at: DateTime<Utc>,
}

/// Profile fields from Telegram auth sources.
#[derive(Default)]
pub struct TelegramProfile<'a> {
    pub first_name: Option<&'a str>,
    pub last_name: Option<&'a str>,
    pub photo_url: Option<&'a str>,
    /// The client's UI language as reported by Telegram. Only recorded when the user has no
    /// stored preference yet — an explicit choice made in the bot is never overridden.
    pub language: Option<Lang>,
}

/// Upsert a Telegram user and auto-grant the one-time real trial if they haven't used one.
///
/// - Inserts or updates the user row (profile fields only fill in when provided).
/// - If `trial_used_at` is NULL, grants the "basic" plan for its `trial_minutes`
///   (see [`grant_real_trial_if_unused`]).
pub async fn upsert_user(
    pool: &DbPool,
    telegram_id: i64,
    username: Option<&str>,
    profile: TelegramProfile<'_>,
    is_admin_from_config: bool,
) -> Result<UpsertResult> {
    let row = sqlx::query!(
        r#"
        INSERT INTO users (telegram_id, username, first_name, last_name, photo_url, is_admin, language)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT (telegram_id) WHERE telegram_id IS NOT NULL DO UPDATE SET
            username = COALESCE($2, users.username),
            first_name = COALESCE($3, users.first_name),
            last_name = COALESCE($4, users.last_name),
            photo_url = COALESCE($5, users.photo_url),
            is_admin = users.is_admin OR $6,
            language = COALESCE(users.language, $7)
        RETURNING id, username, first_name, last_name, photo_url, is_admin, trial_used_at
        "#,
        telegram_id,
        username,
        profile.first_name,
        profile.last_name,
        profile.photo_url,
        is_admin_from_config,
        profile.language as _,
    )
    .fetch_one(pool)
    .await?;

    let trial = grant_real_trial_if_unused(pool, row.id).await?;

    Ok(UpsertResult {
        id: row.id,
        username: row.username,
        first_name: row.first_name,
        last_name: row.last_name,
        photo_url: row.photo_url,
        is_admin: row.is_admin,
        trial,
    })
}

/// Grant a trial subscription on `plan_name` for the duration stored on that plan
/// (`trial_minutes`). When `consume_real_trial` is true, atomically claims the user's
/// one-time `trial_used_at` and no-ops if it was already used. Returns what was granted,
/// or `None` if nothing was: the trial was already used, or the plan is missing or has no
/// `trial_minutes` — in which case `trial_used_at` is left untouched.
///
/// Plan lookup, the `trial_used_at` claim and the INSERT run in one transaction, so a
/// failure between them can never burn the one-time trial without granting it.
async fn grant_trial(
    pool: &DbPool,
    user_id: i64,
    plan_name: &str,
    source: SubscriptionSource,
    consume_real_trial: bool,
) -> Result<Option<TrialGrant>> {
    let mut tx = pool.begin().await?;

    let plan = sqlx::query!(
        "SELECT id, display_name, trial_minutes FROM plans WHERE name = $1",
        plan_name
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(plan) = plan else {
        return Ok(None);
    };
    let Some(minutes) = plan.trial_minutes else {
        return Ok(None);
    };

    if consume_real_trial {
        let claimed = sqlx::query!(
            "UPDATE users SET trial_used_at = NOW() WHERE id = $1 AND trial_used_at IS NULL",
            user_id,
        )
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() != 1 {
            return Ok(None);
        }
    }

    // A trial supersedes whatever the user holds (the taster on signup, the basic trial on
    // Telegram link) — there is never more than one current subscription.
    let expires_at = Utc::now() + Duration::minutes(minutes as i64);
    replace_active_subscription(&mut tx, user_id, plan.id, Some(expires_at), source).await?;

    tx.commit().await?;
    Ok(Some(TrialGrant {
        plan_display_name: plan.display_name,
        expires_at,
    }))
}

/// Insert the user's new current subscription, starting now. `expires_at = None` means
/// permanent. Returns its id.
///
/// The `subscriptions_one_current` index rejects this while the user still has a current row,
/// so it is only ever reached through [`replace_active_subscription`], which demotes it first.
async fn insert_subscription(
    tx: &mut PgTransaction<'_>,
    user_id: i64,
    plan_id: i32,
    expires_at: Option<DateTime<Utc>>,
    source: SubscriptionSource,
) -> Result<i64> {
    let id = sqlx::query_scalar!(
        "INSERT INTO subscriptions (user_id, plan_id, starts_at, expires_at, source, is_current) \
         VALUES ($1, $2, NOW(), $3, $4, true) RETURNING id",
        user_id,
        plan_id,
        expires_at,
        source as _,
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(id)
}

/// Supersede the user's current subscription with a new one on `plan_id` starting now.
/// Returns the new subscription's id.
///
/// The ONLY way a subscription comes to exist (trials, Stars purchases, credit-funded switches,
/// admin grants — see migration 0017): the previous current row, if any, is demoted to history
/// and, if it was still running, closed out (`expires_at = NOW()`) so the history shows when it
/// ended. Afterwards the user has exactly one current subscription. Runs inside the caller's
/// transaction so a payment record can be written atomically alongside it.
pub async fn replace_active_subscription(
    tx: &mut PgTransaction<'_>,
    user_id: i64,
    plan_id: i32,
    expires_at: Option<DateTime<Utc>>,
    source: SubscriptionSource,
) -> Result<i64> {
    demote_current_subscriptions(tx, user_id, None).await?;
    insert_subscription(tx, user_id, plan_id, expires_at, source).await
}

/// Turn `user_id`'s current subscription(s) into history, closing out any that is still running.
/// `keep` names a row to leave current (the merge winner); `None` demotes them all.
async fn demote_current_subscriptions(
    tx: &mut PgTransaction<'_>,
    user_id: i64,
    keep: Option<i64>,
) -> Result<()> {
    sqlx::query!(
        "UPDATE subscriptions \
         SET is_current = false, \
             expires_at = LEAST(expires_at, NOW()) \
         WHERE user_id = $1 AND is_current AND id IS DISTINCT FROM $2",
        user_id,
        keep,
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// How long an admin-granted subscription should last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionTerm {
    /// A fixed number of whole days from now.
    Days(u32),
    /// The plan's own `trial_minutes` (sub-day trials such as the taster live here).
    PlanDefault,
    /// No expiry.
    Permanent,
}

/// Why a [`SubscriptionTerm`] could not be turned into an expiry.
#[derive(Debug, thiserror::Error)]
pub enum SubscriptionTermError {
    #[error("plan {0} not found")]
    PlanNotFound(i32),
    #[error("no duration given and the plan has no trial duration")]
    NoDuration,
    #[error("duration is too long to represent")]
    DurationOutOfRange,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Resolve `term` against `plan_id` into an expiry (`None` = permanent), anchored at `now`.
///
/// The plan is looked up even for [`SubscriptionTerm::Days`]/[`Permanent`](SubscriptionTerm),
/// so an unknown plan is reported as such instead of surfacing later as a foreign-key error.
pub async fn resolve_subscription_expires(
    executor: impl PgExecutor<'_>,
    plan_id: i32,
    term: SubscriptionTerm,
    now: DateTime<Utc>,
) -> std::result::Result<Option<DateTime<Utc>>, SubscriptionTermError> {
    let plan_trial_minutes =
        sqlx::query_scalar!("SELECT trial_minutes FROM plans WHERE id = $1", plan_id)
            .fetch_optional(executor)
            .await?
            .ok_or(SubscriptionTermError::PlanNotFound(plan_id))?;

    let minutes = match term {
        SubscriptionTerm::Permanent => return Ok(None),
        SubscriptionTerm::Days(days) => i64::from(days) * 24 * 60,
        SubscriptionTerm::PlanDefault => {
            i64::from(plan_trial_minutes.ok_or(SubscriptionTermError::NoDuration)?)
        }
    };
    Duration::try_minutes(minutes)
        .and_then(|d| now.checked_add_signed(d))
        .map(Some)
        .ok_or(SubscriptionTermError::DurationOutOfRange)
}

/// Whether `user_id` has a subscription that is current right now (permanent or not yet
/// expired). The one definition of "active" the API and the bot gate paid features on.
pub async fn has_active_subscription(executor: impl PgExecutor<'_>, user_id: i64) -> Result<bool> {
    let active = sqlx::query_scalar!(
        r#"SELECT EXISTS(
               SELECT 1 FROM current_subscriptions WHERE user_id = $1 AND is_active
           ) AS "exists!""#,
        user_id,
    )
    .fetch_one(executor)
    .await?;
    Ok(active)
}

/// Admin grant: supersede whatever the user has with `plan_id` until `expires_at`
/// (see [`replace_active_subscription`]). Returns the new subscription's id.
pub async fn grant_subscription(
    tx: &mut PgTransaction<'_>,
    user_id: i64,
    plan_id: i32,
    expires_at: Option<DateTime<Utc>>,
) -> Result<i64> {
    replace_active_subscription(
        tx,
        user_id,
        plan_id,
        expires_at,
        SubscriptionSource::AdminGrant,
    )
    .await
}

/// Grant the one-time real trial (the "basic" plan's `trial_minutes`) if not yet used.
///
/// Atomically claims `trial_used_at`, so concurrent calls grant at most one trial. Returns
/// what was granted on this call, if anything. Keyed on `user_id` so it works for both the
/// Telegram signup path and the credential→Telegram link path.
pub async fn grant_real_trial_if_unused(pool: &DbPool, user_id: i64) -> Result<Option<TrialGrant>> {
    grant_trial(pool, user_id, "basic", SubscriptionSource::Trial, true).await
}

/// Grant the short "taster" trial (the "taster" plan's `trial_minutes`). Does NOT consume
/// `trial_used_at`, so the user can still claim the real trial later via Telegram link.
/// No-op if the 'taster' plan is missing or has no `trial_minutes`.
pub async fn grant_taster_trial(pool: &DbPool, user_id: i64) -> Result<()> {
    grant_trial(pool, user_id, "taster", SubscriptionSource::Taster, false)
        .await
        .map(drop)
}

/// Validate a login and return `(normalized_uid_lowercase, display_form)`.
fn normalize_login(login: &str) -> Result<(String, String)> {
    let display = login.trim();
    if display.len() < 3 || display.len() > 64 {
        return Err(FloppaError::InvalidLogin("must be 3–64 characters".into()));
    }
    if !display
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
    {
        return Err(FloppaError::InvalidLogin(
            "only letters, digits, and . _ - are allowed".into(),
        ));
    }
    Ok((display.to_lowercase(), display.to_string()))
}

/// Create a new credential (login + password) user with `telegram_id` NULL and grant a taster trial.
pub async fn create_credential_user(
    pool: &DbPool,
    login: &str,
    password: &str,
) -> Result<UpsertResult> {
    let (uid, display) = normalize_login(login)?;
    crate::password::validate_password(password)?;
    let secret_hash = crate::password::hash_password(password).await?;

    let mut tx = pool.begin().await?;

    let user = sqlx::query!(
        "INSERT INTO users (telegram_id, username) VALUES (NULL, $1) \
         RETURNING id, username, first_name, last_name, photo_url, is_admin",
        display,
    )
    .fetch_one(&mut *tx)
    .await?;

    let ins = sqlx::query!(
        "INSERT INTO auth_identities (user_id, provider, provider_uid, secret_hash) VALUES ($1, 'password', $2, $3)",
        user.id,
        uid,
        secret_hash,
    )
    .execute(&mut *tx)
    .await;

    match ins {
        Ok(_) => {}
        Err(sqlx::Error::Database(db_err))
            if db_err.constraint() == Some("auth_identities_provider_provider_uid_key") =>
        {
            return Err(FloppaError::CredentialTaken);
        }
        Err(e) => return Err(e.into()),
    }

    tx.commit().await?;

    // Best-effort taster trial after commit (duration from the 'taster' plan; missing = no-op).
    // The account already exists, so a failure here must not turn into a registration error —
    // the client would retry and get "login taken" for an account it cannot log into yet.
    if let Err(e) = grant_taster_trial(pool, user.id).await {
        warn!(user_id = user.id, error = %e, "Failed to grant taster trial after registration");
    }

    Ok(UpsertResult {
        id: user.id,
        username: user.username,
        first_name: user.first_name,
        last_name: user.last_name,
        photo_url: user.photo_url,
        is_admin: user.is_admin,
        trial: None,
    })
}

/// Authenticate a login + password. Returns the `users.id` on success.
///
/// Runs a password verification even when the login is not found (constant-time-ish),
/// to avoid leaking account existence via response timing. Returns `InvalidCredentials`
/// for both "no such login" and "wrong password".
pub async fn find_user_by_credential(pool: &DbPool, login: &str, password: &str) -> Result<i64> {
    let uid = login.trim().to_lowercase();
    let row = sqlx::query!(
        "SELECT id, user_id, secret_hash FROM auth_identities WHERE provider = 'password' AND provider_uid = $1",
        uid,
    )
    .fetch_optional(pool)
    .await?;

    let Some(r) = row else {
        crate::password::dummy_verify(password).await;
        return Err(FloppaError::InvalidCredentials);
    };

    let ok = match r.secret_hash.as_deref() {
        Some(phc) => crate::password::verify_password(password, phc).await,
        None => false,
    };

    if !ok {
        return Err(FloppaError::InvalidCredentials);
    }

    // Bookkeeping only: a failure here must not reject a correct login, but it should be visible.
    if let Err(e) = sqlx::query!(
        "UPDATE auth_identities SET last_login_at = NOW() WHERE id = $1",
        r.id,
    )
    .execute(pool)
    .await
    {
        warn!(identity_id = r.id, error = %e, "Failed to update last_login_at");
    }

    Ok(r.user_id)
}

/// Set (or change) the login+password credential for an existing user. Used by the backup-credential
/// nudge and the account page. Upserts the user's single `password` identity.
pub async fn set_credential_for_user(
    pool: &DbPool,
    user_id: i64,
    login: &str,
    password: &str,
) -> Result<()> {
    let (uid, _display) = normalize_login(login)?;
    crate::password::validate_password(password)?;
    let secret_hash = crate::password::hash_password(password).await?;

    let res = sqlx::query!(
        r#"INSERT INTO auth_identities (user_id, provider, provider_uid, secret_hash)
           VALUES ($1, 'password', $2, $3)
           ON CONFLICT (user_id, provider) DO UPDATE SET provider_uid = $2, secret_hash = $3"#,
        user_id,
        uid,
        secret_hash,
    )
    .execute(pool)
    .await;

    match res {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(db_err))
            if db_err.constraint() == Some("auth_identities_provider_provider_uid_key") =>
        {
            Err(FloppaError::CredentialTaken)
        }
        Err(e) => Err(e.into()),
    }
}

// ── Telegram link / merge ──
//
// The app mints a one-time `telegram_link_codes` row and sends the user to the bot with
// `/start link_<code>`. What happens next depends on whether the Telegram is already attached
// to some account; the bot only renders the outcomes below.

/// The Telegram identity presenting a link code.
#[derive(Debug, Clone, Copy, Default)]
pub struct TelegramIdentity<'a> {
    pub telegram_id: i64,
    pub username: Option<&'a str>,
    pub first_name: Option<&'a str>,
    pub last_name: Option<&'a str>,
    pub language: Option<Lang>,
}

/// What a user sees about an account before agreeing to merge it (see [`MergePrompt`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSummary {
    pub id: i64,
    /// The credential login (`auth_identities.provider_uid`), if the account has one.
    pub login: Option<String>,
    pub created_at: DateTime<Utc>,
    pub devices: i64,
    /// Display name of the active plan, if any.
    pub plan: Option<String>,
}

/// The two accounts a merge would combine: `husk` (this Telegram's established account, folded
/// in and deleted) and `survivor` (the account that minted the link code, kept). Showing the
/// survivor is what lets the user notice a link they did not create themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePrompt {
    pub code: String,
    pub survivor: AccountSummary,
    pub husk: AccountSummary,
}

/// Outcome of `/start link_<code>` (see [`begin_telegram_link`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkStart {
    /// The Telegram was free and is now attached to the account that minted the code.
    Attached { trial: Option<TrialGrant> },
    /// The Telegram already belongs to that very account; the code is spent.
    AlreadyLinked,
    /// The Telegram belongs to a different account — nothing was changed; ask the user to
    /// confirm with [`confirm_telegram_merge`] (the code stays valid until then).
    MergeRequired(MergePrompt),
    /// Unknown, spent or expired code.
    InvalidCode,
}

/// Outcome of confirming a merge prompt (see [`confirm_telegram_merge`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// `husk_id` was folded into `survivor_id` and deleted.
    Merged { survivor_id: i64, husk_id: i64 },
    /// The Telegram already belongs to the account that minted the code (an earlier tap or
    /// `/start` did the work); the code is spent.
    AlreadyLinked,
    /// The established account vanished between prompt and confirmation, so there was nothing
    /// to merge: the Telegram was simply attached to the account that minted the code.
    Attached { trial: Option<TrialGrant> },
    /// Unknown, spent or expired code — or the minting account acquired a Telegram meanwhile.
    InvalidCode,
}

/// The account behind a Telegram user talking to the bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BotUser {
    pub id: i64,
    /// Stored language preference (explicit choice or first-contact client language).
    pub language: Option<Lang>,
}

/// Look up the account a Telegram id is attached to — fetched once at the start of a bot
/// handler instead of a `SELECT id` per step. `None` until the user has `/start`ed.
pub async fn find_bot_user(
    executor: impl PgExecutor<'_>,
    telegram_id: i64,
) -> Result<Option<BotUser>> {
    let row = sqlx::query!(
        r#"SELECT id, language AS "language: Lang" FROM users WHERE telegram_id = $1"#,
        telegram_id,
    )
    .fetch_optional(executor)
    .await?;
    Ok(row.map(|r| BotUser {
        id: r.id,
        language: r.language,
    }))
}

/// Lock a live link code (unspent, unexpired) and return the account that minted it.
async fn lock_link_code(tx: &mut PgTransaction<'_>, code: &str) -> Result<Option<i64>> {
    let user_id = sqlx::query_scalar!(
        "SELECT user_id FROM telegram_link_codes \
         WHERE code = $1 AND consumed_at IS NULL AND expires_at > NOW() FOR UPDATE",
        code,
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(user_id)
}

/// Spend a live link code, stamping how it was used. Returns whether this call spent it.
async fn consume_link_code(
    tx: &mut PgTransaction<'_>,
    code: &str,
    kind: LinkCodeKind,
) -> Result<bool> {
    let spent = sqlx::query!(
        "UPDATE telegram_link_codes SET consumed_at = NOW(), kind = $2 \
         WHERE code = $1 AND consumed_at IS NULL AND expires_at > NOW()",
        code,
        kind as _,
    )
    .execute(&mut **tx)
    .await?;
    Ok(spent.rows_affected() == 1)
}

/// Spend `code` as a simple link and attach `identity` to the account that minted it, filling
/// in profile fields it lacks. Returns that account's id, or `None` when the code was not live
/// or the account already has a Telegram — in which case nothing is changed.
async fn attach_telegram_in_tx(
    tx: &mut PgTransaction<'_>,
    code: &str,
    identity: TelegramIdentity<'_>,
) -> Result<Option<i64>> {
    let Some(session_user_id) = lock_link_code(tx, code).await? else {
        return Ok(None);
    };
    let attached = sqlx::query!(
        r#"UPDATE users SET
               telegram_id = $2,
               username   = COALESCE(username, $3),
               first_name = COALESCE(first_name, $4),
               last_name  = COALESCE(last_name, $5),
               language   = COALESCE(language, $6)
           WHERE id = $1 AND telegram_id IS NULL"#,
        session_user_id,
        identity.telegram_id,
        identity.username,
        identity.first_name,
        identity.last_name,
        identity.language as _,
    )
    .execute(&mut **tx)
    .await?;
    if attached.rows_affected() != 1 {
        return Ok(None);
    }
    consume_link_code(tx, code, LinkCodeKind::Simple).await?;
    Ok(Some(session_user_id))
}

async fn summarize_account(executor: impl PgExecutor<'_>, user_id: i64) -> Result<AccountSummary> {
    let row = sqlx::query!(
        r#"SELECT
               u.id, u.created_at,
               (SELECT provider_uid FROM auth_identities
                  WHERE user_id = u.id AND provider = 'password') AS login,
               (SELECT COUNT(*) FROM app_installations WHERE user_id = u.id) AS "devices!",
               (SELECT cs.plan_display_name FROM current_subscriptions cs
                  WHERE cs.user_id = u.id AND cs.is_active) AS plan
           FROM users u WHERE u.id = $1"#,
        user_id,
    )
    .fetch_one(executor)
    .await?;
    Ok(AccountSummary {
        id: row.id,
        login: row.login,
        created_at: row.created_at,
        devices: row.devices,
        plan: row.plan,
    })
}

/// Handle `/start link_<code>` for `identity`: attach it when it is free, report when it is
/// already on the minting account, or describe both accounts so the user can decide about a
/// merge. Only the attach path changes anything (and spends the code).
pub async fn begin_telegram_link(
    pool: &DbPool,
    code: &str,
    identity: TelegramIdentity<'_>,
) -> Result<LinkStart> {
    let mut tx = pool.begin().await?;
    let Some(session_user_id) = lock_link_code(&mut tx, code).await? else {
        return Ok(LinkStart::InvalidCode);
    };
    let owner = sqlx::query_scalar!(
        "SELECT id FROM users WHERE telegram_id = $1",
        identity.telegram_id,
    )
    .fetch_optional(&mut *tx)
    .await?;

    match owner {
        Some(owner) if owner == session_user_id => {
            consume_link_code(&mut tx, code, LinkCodeKind::Simple).await?;
            tx.commit().await?;
            Ok(LinkStart::AlreadyLinked)
        }
        Some(husk_id) => {
            let survivor = summarize_account(&mut *tx, session_user_id).await?;
            let husk = summarize_account(&mut *tx, husk_id).await?;
            tx.rollback().await?;
            Ok(LinkStart::MergeRequired(MergePrompt {
                code: code.to_owned(),
                survivor,
                husk,
            }))
        }
        None => {
            // Attach under the same code lock and in the same transaction as the ownership
            // check above, so nobody can claim this Telegram in between. Trial claiming is
            // independently idempotent; identity attachment and code consumption are the
            // security-sensitive pair that must commit together.
            let Some(session_user_id) = attach_telegram_in_tx(&mut tx, code, identity).await?
            else {
                tx.rollback().await?;
                return Ok(LinkStart::InvalidCode);
            };
            tx.commit().await?;
            let trial = grant_real_trial_if_unused(pool, session_user_id).await?;
            Ok(LinkStart::Attached { trial })
        }
    }
}

/// The user confirmed a [`MergePrompt`]: fold the account owning `telegram_id` into the account
/// that minted `code`, spending the code in the same transaction. Re-resolves both accounts, so
/// a prompt that sat around while things changed still ends in a consistent state.
pub async fn confirm_telegram_merge(
    pool: &DbPool,
    code: &str,
    identity: TelegramIdentity<'_>,
) -> Result<MergeOutcome> {
    let mut tx = pool.begin().await?;
    let Some(survivor_id) = lock_link_code(&mut tx, code).await? else {
        return Ok(MergeOutcome::InvalidCode);
    };
    let owner = sqlx::query_scalar!(
        "SELECT id FROM users WHERE telegram_id = $1",
        identity.telegram_id,
    )
    .fetch_optional(&mut *tx)
    .await?;

    match owner {
        Some(owner) if owner == survivor_id => {
            consume_link_code(&mut tx, code, LinkCodeKind::Simple).await?;
            tx.commit().await?;
            Ok(MergeOutcome::AlreadyLinked)
        }
        Some(husk_id) => {
            if !merge_telegram_into_session_in_tx(&mut tx, survivor_id, husk_id).await? {
                tx.rollback().await?;
                return Ok(MergeOutcome::InvalidCode);
            }
            consume_link_code(&mut tx, code, LinkCodeKind::Merge).await?;
            tx.commit().await?;
            warn!(
                "Merged Telegram account user_id={husk_id} into user_id={survivor_id} \
                 (telegram_id={})",
                identity.telegram_id
            );
            Ok(MergeOutcome::Merged {
                survivor_id,
                husk_id,
            })
        }
        None => {
            let Some(session_user_id) = attach_telegram_in_tx(&mut tx, code, identity).await?
            else {
                tx.rollback().await?;
                return Ok(MergeOutcome::InvalidCode);
            };
            tx.commit().await?;
            let trial = grant_real_trial_if_unused(pool, session_user_id).await?;
            Ok(MergeOutcome::Attached { trial })
        }
    }
}

/// Merge the established Telegram account `husk_id` INTO the current-session account `survivor_id`
/// (which must have no Telegram yet), then delete the husk. The survivor keeps its `id` so the
/// caller's JWT stays valid (no logout). Every `user_id` FK is re-pointed BEFORE the delete to
/// avoid `ON DELETE CASCADE` silently destroying data (and the RESTRICT on `payments`).
///
/// Returns `Ok(true)` on a successful merge, `Ok(false)` if the preconditions no longer hold
/// (a race — survivor already has a Telegram, or the husk lost it); the transaction makes no
/// changes in that case.
///
/// Production code only merges through [`confirm_telegram_merge`], where the link code that
/// authorised it is spent in the same transaction; this pool-level wrapper exists for the
/// merge tests alone and must not become a way around the code.
#[cfg(test)]
async fn merge_telegram_into_session(
    pool: &DbPool,
    survivor_id: i64,
    husk_id: i64,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    if !merge_telegram_into_session_in_tx(&mut tx, survivor_id, husk_id).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// [`merge_telegram_into_session`] inside the caller's transaction, so the link code that
/// authorised the merge can be spent atomically with it. Makes no changes when it returns
/// `Ok(false)`; the caller decides whether to roll back.
async fn merge_telegram_into_session_in_tx(
    tx: &mut PgTransaction<'_>,
    survivor_id: i64,
    husk_id: i64,
) -> Result<bool> {
    if survivor_id == husk_id {
        return Ok(false);
    }

    // Lock both rows and capture the husk's fields.
    let husk = sqlx::query!(
        r#"SELECT telegram_id, username, first_name, last_name, photo_url, language,
                  is_admin, trial_used_at, created_at
           FROM users WHERE id = $1 FOR UPDATE"#,
        husk_id,
    )
    .fetch_one(&mut **tx)
    .await?;
    let survivor = sqlx::query!(
        "SELECT telegram_id FROM users WHERE id = $1 FOR UPDATE",
        survivor_id,
    )
    .fetch_one(&mut **tx)
    .await?;

    // Preconditions: survivor has no Telegram, husk still owns one.
    let Some(tg_id) = husk.telegram_id else {
        return Ok(false);
    };
    if survivor.telegram_id.is_some() {
        return Ok(false);
    }

    // 1. Reconcile user-level columns onto the survivor (LEAST ignores NULLs in Postgres, so an
    //    already-used trial on either side marks the merged account as trial-used).
    //    `is_admin` is deliberately NOT carried over: a merge link is minted by any credential
    //    account, so inheriting the husk's admin flag would turn a phished link into a privilege
    //    escalation. Admin rights come from config / an explicit admin action only.
    sqlx::query!(
        r#"UPDATE users SET
               trial_used_at = LEAST(trial_used_at, $2),
               created_at    = LEAST(created_at, $3)
           WHERE id = $1"#,
        survivor_id,
        husk.trial_used_at,
        husk.created_at,
    )
    .execute(&mut **tx)
    .await?;

    // Revoke the husk's VLESS (fires the daemon notify) before it is deleted.
    sqlx::query!("UPDATE users SET vless_uuid = NULL WHERE id = $1", husk_id)
        .execute(&mut **tx)
        .await?;

    // 2. Free the husk's telegram_id before assigning it to the survivor (partial-unique).
    sqlx::query!("UPDATE users SET telegram_id = NULL WHERE id = $1", husk_id)
        .execute(&mut **tx)
        .await?;

    // 3. Move telegram_id + profile onto the survivor (COALESCE keeps the survivor's own values).
    sqlx::query!(
        r#"UPDATE users SET
               telegram_id = $2,
               username    = COALESCE(username, $3),
               first_name  = COALESCE(first_name, $4),
               last_name   = COALESCE(last_name, $5),
               photo_url   = COALESCE(photo_url, $6),
               language    = COALESCE(language, $7)
           WHERE id = $1"#,
        survivor_id,
        tg_id,
        husk.username,
        husk.first_name,
        husk.last_name,
        husk.photo_url,
        husk.language,
    )
    .execute(&mut **tx)
    .await?;

    // 4. Re-point every child FK husk → survivor BEFORE deleting the husk.
    // 4a. app_installations (UNIQUE(user_id, device_id)): re-point peers off doomed husk
    //     installations, drop the duplicates, then move the rest.
    //
    //     The typical merge happens on the SAME device (the user created a credential account
    //     on their phone, connected, then linked Telegram), so the survivor often already holds
    //     a live peer for the same (device, protocol). Re-pointing the husk's peer onto that
    //     installation would violate `peers_installation_protocol_active`; queue such husk peers
    //     for daemon removal first (the survivor's peer is the one the client actually uses).
    sqlx::query!(
        r#"UPDATE peers p SET sync_status = $3
           FROM app_installations h
           JOIN app_installations s ON s.user_id = $1 AND s.device_id = h.device_id
           WHERE h.user_id = $2 AND p.installation_id = h.id
             AND p.sync_status NOT IN ('removed', 'pending_remove')
             AND EXISTS (
                 SELECT 1 FROM peers sp
                 WHERE sp.installation_id = s.id AND sp.protocol = p.protocol
                   AND sp.sync_status NOT IN ('removed', 'pending_remove')
             )"#,
        survivor_id,
        husk_id,
        PeerSyncStatus::PendingRemove as _,
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query!(
        r#"UPDATE peers p SET installation_id = s.id
           FROM app_installations h
           JOIN app_installations s ON s.user_id = $1 AND s.device_id = h.device_id
           WHERE h.user_id = $2 AND p.installation_id = h.id"#,
        survivor_id,
        husk_id,
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query!(
        r#"DELETE FROM app_installations h
           USING app_installations s
           WHERE h.user_id = $2 AND s.user_id = $1 AND h.device_id = s.device_id"#,
        survivor_id,
        husk_id,
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query!(
        "UPDATE app_installations SET user_id = $1 WHERE user_id = $2",
        survivor_id,
        husk_id,
    )
    .execute(&mut **tx)
    .await?;

    // 4b–4d. peers (CASCADE), payments (RESTRICT), subscriptions + notification_log (CASCADE).
    sqlx::query!(
        "UPDATE peers SET user_id = $1 WHERE user_id = $2",
        survivor_id,
        husk_id
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query!(
        "UPDATE payments SET user_id = $1 WHERE user_id = $2",
        survivor_id,
        husk_id
    )
    .execute(&mut **tx)
    .await?;
    //     Subscriptions: both sides may hold a current one, and the merged account gets exactly
    //     one — the later-expiring (permanent wins). The other is demoted and closed out BEFORE
    //     the re-point, which the `subscriptions_one_current` index would otherwise reject.
    let winner = sqlx::query_scalar!(
        "SELECT id FROM subscriptions \
         WHERE user_id IN ($1, $2) AND is_current \
         ORDER BY expires_at DESC NULLS FIRST, id DESC \
         LIMIT 1",
        survivor_id,
        husk_id,
    )
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(winner) = winner {
        demote_current_subscriptions(tx, survivor_id, Some(winner)).await?;
        demote_current_subscriptions(tx, husk_id, Some(winner)).await?;
    }
    sqlx::query!(
        "UPDATE subscriptions SET user_id = $1 WHERE user_id = $2",
        survivor_id,
        husk_id
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query!(
        "UPDATE notification_log SET user_id = $1 WHERE user_id = $2",
        survivor_id,
        husk_id
    )
    .execute(&mut **tx)
    .await?;

    // auth_identities + telegram_link_codes are intentionally NOT re-pointed: the husk's are
    // discarded via ON DELETE CASCADE (survivor's own login credentials win, by design).

    // 5. Delete the now-empty husk.
    sqlx::query!("DELETE FROM users WHERE id = $1", husk_id)
        .execute(&mut **tx)
        .await?;

    // 6. Re-pointing rows by user_id fires no trigger (notify_subscription_changed only watches
    //    plan_id/expires_at), yet the survivor's peers must now be rate-limited by the plan it
    //    just inherited. Tell the daemon explicitly; the payload is the user_id it recomputes for.
    sqlx::query!(
        "SELECT pg_notify('subscription_changed', ($1::bigint)::text)",
        survivor_id
    )
    .execute(&mut **tx)
    .await?;

    Ok(true)
}

/// Server-side context needed for peer creation.
pub struct CreatePeerContext<'a> {
    pub pool: &'a DbPool,
    pub config: &'a Config,
    pub encryption_key: &'a [u8; 32],
    pub wg_public_key: &'a str,
    /// AmneziaWG server public key — required only when creating AmneziaWG peers.
    pub awg_public_key: Option<&'a str>,
}

/// Client-provided options when creating a peer. `Default` is a standalone (no installation)
/// AmneziaWG peer — AmneziaWG is the client default, see [`Protocol`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CreatePeerOptions {
    pub installation_id: Option<i64>,
    /// Tunnel protocol.
    pub protocol: Protocol,
}

/// Result of peer creation.
pub struct CreatePeerResult {
    pub id: i64,
    pub assigned_ip: String,
    pub private_key_plaintext: String,
    /// WireGuard .conf text
    pub config: String,
}

/// Create a new WireGuard peer for a user.
///
/// Checks subscription + peer limit, then generates x25519 keypair,
/// encrypts private key, allocates IP, and generates .conf.
///
/// Uses a transaction with FOR UPDATE to prevent concurrent peer limit violations.
pub async fn create_peer(
    ctx: &CreatePeerContext<'_>,
    user_id: i64,
    options: CreatePeerOptions,
) -> Result<CreatePeerResult> {
    create_peer_in_region(ctx, user_id, options, None).await
}

/// Create an exported config in a region granted by the user's active plan.
/// Device-bound peers instead inherit their installation's selected region.
pub async fn create_standalone_peer(
    ctx: &CreatePeerContext<'_>,
    user_id: i64,
    protocol: Protocol,
    region_id: &str,
) -> Result<CreatePeerResult> {
    create_peer_in_region(
        ctx,
        user_id,
        CreatePeerOptions {
            installation_id: None,
            protocol,
        },
        Some(region_id),
    )
    .await
}

async fn create_peer_in_region(
    ctx: &CreatePeerContext<'_>,
    user_id: i64,
    options: CreatePeerOptions,
    standalone_region: Option<&str>,
) -> Result<CreatePeerResult> {
    let CreatePeerOptions {
        installation_id,
        protocol,
    } = options;

    // Resolve everything protocol-specific up front, BEFORE any row is written: an AmneziaWG
    // peer must not be committed only to fail on a missing server key afterwards (the daemon
    // would then try to serve a peer nobody can connect to).
    let (subnet, server_ip, awg) = match protocol {
        Protocol::WireGuard => {
            let wg = &ctx.config.wireguard;
            (wg.client_subnet, wg.get_server_ip(), None)
        }
        Protocol::AmneziaWg => {
            let awg = ctx
                .config
                .amneziawg
                .as_ref()
                .ok_or(FloppaError::AmneziaWgNotConfigured)?;
            let awg_public_key = ctx
                .awg_public_key
                .ok_or(FloppaError::AmneziaWgNotConfigured)?;
            (
                awg.client_subnet,
                awg.get_server_ip(),
                Some((awg, awg_public_key)),
            )
        }
    };

    // Transaction: check limit + allocate resources + insert peer atomically
    let mut tx = ctx.pool.begin().await?;

    // Lock the current subscription row to serialize concurrent peer creations for this user.
    // The lock is taken on the base table: a locking clause on the view would lock the plan
    // row too and serialize every user on that plan.
    let max_peers = sqlx::query_scalar!(
        r#"
        SELECT cs.max_peers AS "max_peers!"
        FROM current_subscriptions cs
        WHERE cs.id = (SELECT id FROM subscriptions WHERE user_id = $1 AND is_current FOR UPDATE)
          AND cs.is_active
        "#,
        user_id,
    )
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(FloppaError::NoActiveSubscription)?;

    // A caller may only attach a peer to one of their own installations. Locking the row also
    // serializes concurrent peer creation for the same device, so the duplicate check below is
    // race-free even before the database unique index is considered.
    let region_id = if let Some(id) = installation_id {
        let installation = sqlx::query_as::<_, (i64, String)>(
            "SELECT id, region_id FROM app_installations WHERE id = $1 AND user_id = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some((_, region_id)) = installation else {
            return Err(FloppaError::InvalidInstallation(id));
        };

        let duplicate = sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS(
                SELECT 1 FROM peers
                WHERE installation_id = $1 AND protocol = $2
                  AND sync_status NOT IN ('removed', 'pending_remove')
            )"#,
        )
        .bind(id)
        .bind(protocol)
        .fetch_one(&mut *tx)
        .await?;

        if duplicate {
            return Err(FloppaError::PeerAlreadyExists {
                installation_id: id,
                protocol: protocol.as_db_str(),
            });
        }
        region_id
    } else {
        let region_id = standalone_region.unwrap_or("europe");
        let allowed = sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS(
                SELECT 1 FROM current_subscriptions cs
                JOIN plan_regions pr ON pr.plan_id = cs.plan_id
                JOIN regions r ON r.id = pr.region_id AND r.is_active
                WHERE cs.user_id = $1 AND cs.is_active AND r.id = $2
            )"#,
        )
        .bind(user_id)
        .bind(region_id)
        .fetch_one(&mut *tx)
        .await?;
        if !allowed {
            return Err(FloppaError::RegionNotAvailable(region_id.to_owned()));
        }
        region_id.to_owned()
    };

    // Slots are counted per-device: a client device (installation) is ONE slot no matter how many
    // protocol peers it holds (WireGuard + AmneziaWG share a slot), while each standalone exported
    // config (no installation) is its own slot.
    let slots_used = sqlx::query_scalar!(
        r#"
        SELECT (
            (SELECT COUNT(*) FROM vpn_device_slots WHERE user_id = $1)
          + (SELECT COUNT(*) FROM peers
             WHERE user_id = $1 AND sync_status != 'removed' AND installation_id IS NULL)
        )::int
        "#,
        user_id,
    )
    .fetch_one(&mut *tx)
    .await?
    .unwrap_or(0);

    // Adding another protocol to a device that already has a peer is free (same slot). A standalone
    // config (no installation) always consumes a new slot.
    let consumes_new_slot = match installation_id {
        Some(id) => {
            let device_has_peer = sqlx::query_scalar!(
                r#"SELECT EXISTS(SELECT 1 FROM vpn_device_slots WHERE user_id = $1 AND installation_id = $2)"#,
                user_id,
                id,
            )
            .fetch_one(&mut *tx)
            .await?
            .unwrap_or(false);
            !device_has_peer
        }
        None => true,
    };

    if consumes_new_slot && slots_used >= max_peers {
        return Err(FloppaError::PeerLimitReached {
            current: slots_used,
            max: max_peers,
        });
    }

    let (private_key, public_key) = crate::wg_keys::generate_keypair()?;

    let encrypted_private_key = encrypt_private_key(private_key.as_base64(), ctx.encryption_key)?;

    let assigned_ip = allocate_ip_tx(&mut tx, subnet, &[server_ip])
        .await?
        .to_string();

    let peer_id = sqlx::query_scalar!(
        r#"
        INSERT INTO peers (user_id, public_key, private_key_encrypted, assigned_ip, sync_status, installation_id, protocol, region_id)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        RETURNING id
        "#,
        user_id,
        public_key.as_base64(),
        &encrypted_private_key,
        &assigned_ip,
        PeerSyncStatus::PendingAdd as _,
        installation_id,
        protocol as _,
        &region_id,
    )
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    let (iface, server_public_key) = match awg {
        None => (&ctx.config.wireguard, ctx.wg_public_key),
        Some((awg, awg_public_key)) => (awg, awg_public_key),
    };
    let config = generate_tunnel_config(
        private_key.as_base64(),
        &assigned_ip,
        iface,
        server_public_key,
    );

    Ok(CreatePeerResult {
        id: peer_id,
        assigned_ip,
        private_key_plaintext: private_key.as_base64().to_string(),
        config,
    })
}

/// Lock-free allocation for the allocator's own tests. Production allocates only through
/// [`create_peer`], which serializes allocators with an advisory lock.
#[cfg(test)]
async fn allocate_ip(
    pool: &DbPool,
    subnet: Ipv4Network,
    reserved: &[Ipv4Addr],
) -> Result<Ipv4Addr> {
    allocate_ip_inner(pool, subnet, reserved).await
}

/// Allocate IP within a transaction.
async fn allocate_ip_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    subnet: Ipv4Network,
    reserved: &[Ipv4Addr],
) -> Result<Ipv4Addr> {
    // IP selection is read-then-insert. Serialize allocators for the same subnet across all users
    // so two transactions cannot select the same address and make one fail on the unique index.
    // The lock key is the (network address, prefix) pair, so "10.100.0.0/24" and "10.100.0.5/24"
    // — the same network — contend on the same lock.
    sqlx::query("SELECT pg_advisory_xact_lock($1::int, $2::int)")
        .bind(u32::from(subnet.network()) as i32)
        .bind(i32::from(subnet.prefix()))
        .execute(&mut **tx)
        .await?;
    allocate_ip_inner(&mut **tx, subnet, reserved).await
}

/// Pick the lowest host address of `subnet` that is neither `reserved` (the server's own
/// address) nor held by a live peer. The network and broadcast addresses are never handed out.
// Kept as runtime query because it uses a generic executor (pool or transaction)
async fn allocate_ip_inner<'e, E>(
    executor: E,
    subnet: Ipv4Network,
    reserved: &[Ipv4Addr],
) -> Result<Ipv4Addr>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let assigned: Vec<Option<String>> =
        sqlx::query_scalar("SELECT assigned_ip FROM peers WHERE sync_status != 'removed'")
            .fetch_all(executor)
            .await?;

    let taken: HashSet<Ipv4Addr> = assigned
        .iter()
        .filter_map(|ip| ip.as_ref()?.parse().ok())
        .chain(reserved.iter().copied())
        .collect();

    subnet
        .iter()
        .filter(|ip| *ip != subnet.network() && *ip != subnet.broadcast())
        .find(|ip| !taken.contains(ip))
        .ok_or(FloppaError::NoAvailableIps)
}

/// Return the user's VLESS UUID, minting one if the user has none yet.
///
/// Get-or-create in a single statement: `COALESCE(vless_uuid, $new)` under the row lock the
/// UPDATE takes, so two concurrent first requests (the app and the bot, say) agree on one UUID
/// instead of the second overwriting the first. Assigning a UUID fires the `vless_user_changed`
/// notify that floppa-vless listens for.
pub async fn ensure_vless_uuid(executor: impl PgExecutor<'_>, user_id: i64) -> Result<Uuid> {
    let candidate = Uuid::new_v4().to_string();
    let stored = sqlx::query_scalar!(
        r#"UPDATE users SET vless_uuid = COALESCE(vless_uuid, $1)
           WHERE id = $2 RETURNING vless_uuid AS "vless_uuid!""#,
        candidate,
        user_id,
    )
    .fetch_one(executor)
    .await?;
    Ok(stored.parse()?)
}

/// Replace the user's VLESS UUID with a fresh one; the old one stops working as soon as
/// floppa-vless picks up the `vless_user_changed` notify. Returns `None` when the user has no
/// UUID to rotate (or does not exist) — nothing is minted in that case, use
/// [`ensure_vless_uuid`] for that.
pub async fn rotate_vless_uuid(
    executor: impl PgExecutor<'_>,
    user_id: i64,
) -> Result<Option<Uuid>> {
    let fresh = Uuid::new_v4().to_string();
    let stored = sqlx::query_scalar!(
        r#"UPDATE users SET vless_uuid = $1
           WHERE id = $2 AND vless_uuid IS NOT NULL RETURNING vless_uuid AS "vless_uuid!""#,
        fresh,
        user_id,
    )
    .fetch_optional(executor)
    .await?;
    stored.map(|u| u.parse()).transpose().map_err(Into::into)
}

/// Queue a peer for removal by the daemon: `active`/`pending_add` → `pending_remove`.
///
/// `owner` restricts the change to a peer of that user (the self-service path); `None` is the
/// admin path. Returns whether a row changed — `false` means the peer does not exist, belongs to
/// someone else, or is already on its way out (`pending_remove`/`removed`), all of which callers
/// treat as "nothing to do" rather than an error.
pub async fn mark_peer_for_removal(
    executor: impl PgExecutor<'_>,
    peer_id: i64,
    owner: Option<i64>,
) -> Result<bool> {
    let result = sqlx::query!(
        r#"UPDATE peers SET sync_status = $1
           WHERE id = $2
             AND ($3::bigint IS NULL OR user_id = $3)
             AND sync_status IN ('active', 'pending_add')"#,
        PeerSyncStatus::PendingRemove as _,
        peer_id,
        owner,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Queue every live (`active`/`pending_add`) peer of `user_id` for removal. Returns how many
/// peers changed — `0` means the user had nothing the daemon still serves.
pub async fn mark_user_peers_for_removal(
    executor: impl PgExecutor<'_>,
    user_id: i64,
) -> Result<u64> {
    let result = sqlx::query!(
        r#"UPDATE peers SET sync_status = $1
           WHERE user_id = $2 AND sync_status IN ('active', 'pending_add')"#,
        PeerSyncStatus::PendingRemove as _,
        user_id,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// Prepare an installation's peers for the installation row being deleted: its live peers are
/// queued for removal (a device that no longer exists must not keep a tunnel — or a peer slot),
/// and every peer that pointed at it, live or historical, is detached so the FK allows the
/// DELETE. Runs in the caller's transaction so the delete is atomic with it. Returns how many
/// peers were queued for removal.
pub async fn release_installation_peers(
    tx: &mut PgTransaction<'_>,
    installation_id: i64,
) -> Result<u64> {
    let queued = sqlx::query!(
        r#"UPDATE peers SET sync_status = $1
           WHERE installation_id = $2 AND sync_status IN ('active', 'pending_add')"#,
        PeerSyncStatus::PendingRemove as _,
        installation_id,
    )
    .execute(&mut **tx)
    .await?
    .rows_affected();
    sqlx::query!(
        "UPDATE peers SET installation_id = NULL WHERE installation_id = $1",
        installation_id,
    )
    .execute(&mut **tx)
    .await?;
    Ok(queued)
}

/// A live peer together with the installation (device) it belongs to.
#[derive(Debug, Clone)]
pub struct DevicePeer {
    pub id: i64,
    pub assigned_ip: String,
    pub sync_status: PeerSyncStatus,
    pub protocol: Protocol,
    pub region_id: String,
    pub last_handshake: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub device_id: String,
    pub device_name: Option<String>,
}

/// Find the live (not removed / pending removal) peer a user's device holds for `protocol`.
///
/// A device may hold one live peer per protocol, so the protocol is part of the lookup.
pub async fn find_peer_by_device_id(
    executor: impl PgExecutor<'_>,
    user_id: i64,
    device_id: &str,
    protocol: Protocol,
) -> Result<Option<DevicePeer>> {
    let peer = sqlx::query_as!(
        DevicePeer,
        r#"
        SELECT p.id, p.assigned_ip, p.sync_status AS "sync_status: PeerSyncStatus",
               p.protocol AS "protocol: Protocol", p.region_id, p.last_handshake, p.created_at,
               ai.device_id, ai.device_name
        FROM peers p
        JOIN app_installations ai ON p.installation_id = ai.id
        WHERE p.user_id = $1 AND ai.device_id = $2 AND p.protocol = $3
          AND p.sync_status NOT IN ('removed', 'pending_remove')
        "#,
        user_id,
        device_id,
        protocol as _,
    )
    .fetch_optional(executor)
    .await?;

    Ok(peer)
}

/// Upsert an app installation record. Updates last_seen_at and optional fields on conflict.
pub async fn upsert_installation(
    pool: &DbPool,
    user_id: i64,
    device_id: &str,
    device_name: Option<&str>,
    platform: Option<&str>,
    app_version: Option<&str>,
) -> Result<crate::models::AppInstallation> {
    let row = sqlx::query_as!(
        crate::models::AppInstallation,
        r#"
        INSERT INTO app_installations (user_id, device_id, device_name, platform, app_version)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (user_id, device_id) DO UPDATE SET
            device_name = COALESCE($3, app_installations.device_name),
            platform = COALESCE($4, app_installations.platform),
            app_version = COALESCE($5, app_installations.app_version),
            last_seen_at = NOW()
        RETURNING id, user_id, device_id, device_name, platform, app_version, region_id, last_seen_at, created_at
        "#,
        user_id,
        device_id,
        device_name,
        platform,
        app_version,
    )
    .fetch_one(pool)
    .await?;

    Ok(row)
}

// ── Sessions ──
//
// Every JWT issued since migration 0018 carries a `sessions.id` as its `jti`; the server's auth
// extractor rejects a token whose row is missing or revoked, which is what makes a token
// revocable at all. Tokens from before that carry no `jti`: they stay valid until they expire
// unless `users.tokens_valid_after` says otherwise — a cutoff that only those legacy tokens are
// checked against, since a session-backed token is governed by its row.

/// Mint a session for a user who just authenticated. The returned id becomes the token's `jti`.
pub async fn create_session(
    executor: impl PgExecutor<'_>,
    user_id: i64,
    kind: SessionKind,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query!(
        "INSERT INTO sessions (id, user_id, kind) VALUES ($1, $2, $3)",
        id,
        user_id,
        kind as _,
    )
    .execute(executor)
    .await?;
    Ok(id)
}

/// Record activity on a live session. Callers throttle this (see the server's auth extractor);
/// the query itself is unconditional apart from ignoring revoked rows.
pub async fn touch_session(executor: impl PgExecutor<'_>, session_id: Uuid) -> Result<()> {
    sqlx::query!(
        "UPDATE sessions SET last_seen_at = NOW() WHERE id = $1 AND revoked_at IS NULL",
        session_id,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Attach the device that reported itself while holding `session_id` to that session, so the
/// owner can tell their sessions apart. `label` is kept when the caller has nothing better.
/// Scoped to `user_id`: a session can only ever be bound to its own user's installation.
pub async fn bind_session_installation(
    executor: impl PgExecutor<'_>,
    session_id: Uuid,
    user_id: i64,
    installation_id: i64,
    label: Option<&str>,
) -> Result<()> {
    sqlx::query!(
        r#"UPDATE sessions SET installation_id = $3, label = COALESCE($4, label)
           WHERE id = $1 AND user_id = $2"#,
        session_id,
        user_id,
        installation_id,
        label,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// The live sessions of `user_id`, most recently seen first. Rows idle longer than `max_idle`
/// are left out: their token has expired (a session-backed token is refreshed on activity,
/// and activity bumps `last_seen_at`), so they can no longer be used.
pub async fn list_sessions(
    executor: impl PgExecutor<'_>,
    user_id: i64,
    max_idle: Duration,
) -> Result<Vec<SessionRecord>> {
    let seen_after = Utc::now() - max_idle;
    let rows = sqlx::query_as!(
        SessionRecord,
        r#"SELECT s.id, s.kind AS "kind: SessionKind", s.created_at, s.last_seen_at, s.label,
                  s.installation_id, ai.device_name, ai.platform
           FROM sessions s
           LEFT JOIN app_installations ai ON ai.id = s.installation_id
           WHERE s.user_id = $1 AND s.revoked_at IS NULL AND s.last_seen_at > $2
           ORDER BY s.last_seen_at DESC"#,
        user_id,
        seen_after,
    )
    .fetch_all(executor)
    .await?;
    Ok(rows)
}

/// Revoke one live session. `owner` restricts it to a session of that user (the self-service
/// path); `None` is the admin path. `false` when nothing changed: no such session, someone
/// else's, or already revoked.
pub async fn revoke_session(
    executor: impl PgExecutor<'_>,
    session_id: Uuid,
    owner: Option<i64>,
) -> Result<bool> {
    let result = sqlx::query!(
        r#"UPDATE sessions SET revoked_at = NOW()
           WHERE id = $1 AND ($2::bigint IS NULL OR user_id = $2) AND revoked_at IS NULL"#,
        session_id,
        owner,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Log a user out everywhere except, optionally, the session making the request: every other
/// live session is revoked and the legacy-token cutoff (`users.tokens_valid_after`) moves to
/// now, so tokens that predate sessions die too. One statement, so a failure changes nothing.
/// Returns how many sessions were revoked.
///
/// `keep = None` is the true "everywhere" — the caller's own token included.
pub async fn revoke_sessions_except(
    executor: impl PgExecutor<'_>,
    user_id: i64,
    keep: Option<Uuid>,
) -> Result<u64> {
    let result = sqlx::query!(
        r#"WITH cutoff AS (
               UPDATE users SET tokens_valid_after = NOW() WHERE id = $1
           )
           UPDATE sessions SET revoked_at = NOW()
           WHERE user_id = $1 AND revoked_at IS NULL AND ($2::uuid IS NULL OR id <> $2)"#,
        user_id,
        keep,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// Revoke the sessions bound to an installation that is being deleted: a device the user (or
/// an admin) removed must not stay logged in. Returns how many sessions were revoked.
pub async fn revoke_installation_sessions(
    executor: impl PgExecutor<'_>,
    installation_id: i64,
) -> Result<u64> {
    let result = sqlx::query!(
        r#"UPDATE sessions SET revoked_at = NOW()
           WHERE installation_id = $1 AND revoked_at IS NULL"#,
        installation_id,
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// Render a client `.conf` for a WireGuard or AmneziaWG peer of `iface`.
///
/// The AmneziaWG form is the standard WireGuard `.conf` plus `MTU` and the interface-wide
/// obfuscation params in `[Interface]`, echoed verbatim from the server config so both ends
/// agree. The same text is parsed by the Tauri client (→ gotatun `AwgConfig`) and importable
/// into the official WireGuard/Amnezia clients.
pub fn generate_tunnel_config(
    private_key: &str,
    assigned_ip: &str,
    iface: &TunnelInterfaceConfig,
    server_public_key: &str,
) -> String {
    let dns = iface.dns.join(", ");

    let mut interface = format!(
        "[Interface]\nPrivateKey = {private_key}\nAddress = {assigned_ip}/32\nDNS = {dns}\n"
    );
    if let Some(mtu) = iface.mtu {
        interface.push_str(&format!("MTU = {mtu}\n"));
    }
    if let Some(o) = &iface.obfuscation {
        // Obfuscation params (AmneziaWG 2.0). H/S must match both ends; Jc/I are initiator-side.
        interface.push_str(&format!(
            "Jc = {}\nJmin = {}\nJmax = {}\n",
            o.jc, o.jmin, o.jmax
        ));
        interface.push_str(&format!(
            "S1 = {}\nS2 = {}\nS3 = {}\nS4 = {}\n",
            o.s1, o.s2, o.s3, o.s4
        ));
        interface.push_str(&format!(
            "H1 = {}\nH2 = {}\nH3 = {}\nH4 = {}\n",
            o.h1, o.h2, o.h3, o.h4
        ));
        for (n, val) in [(1, &o.i1), (2, &o.i2), (3, &o.i3), (4, &o.i4), (5, &o.i5)] {
            if !val.is_empty() {
                interface.push_str(&format!("I{n} = {val}\n"));
            }
        }
    }

    format!(
        "{interface}\n[Peer]\nPublicKey = {server_public_key}\nEndpoint = {endpoint}\nAllowedIPs = {allowed_ips}\nPersistentKeepalive = 25\n",
        endpoint = iface.endpoint,
        allowed_ips = iface.allowed_ips,
    )
}

/// Generate a VLESS+REALITY URI for a client.
///
/// `reality_public_key` comes from `Secrets.vless.reality_public_key`.
pub fn generate_vless_uri(uuid: &str, config: &Config, reality_public_key: &str) -> Result<String> {
    let vless = config
        .vless
        .as_ref()
        .ok_or(FloppaError::VlessNotConfigured)?;

    Ok(format!(
        "vless://{}@{}?encryption=none&flow={}&security=reality&sni={}&pbk={}&sid={}&type=tcp",
        uuid, vless.endpoint, vless.flow, vless.sni, reality_public_key, vless.short_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AwgObfuscation;

    fn test_config() -> Config {
        Config {
            wireguard: TunnelInterfaceConfig {
                interface: "wg-test".into(),
                endpoint: "vpn.test.com:51820".into(),
                listen_port: None,
                client_subnet: "10.200.0.0/24".parse().unwrap(),
                server_ip: None,
                dns: vec!["8.8.8.8".into()],
                allowed_ips: "0.0.0.0/0, ::/0".into(),
                rate_limit: None,
                mtu: None,
                obfuscation: None,
            },
            amneziawg: None,
            vless: None,
            bot: None,
            auth: None,
            allowed_origins: vec![],
            min_client_version: None,
            metrics: None,
            regions: Default::default(),
            isolation: Default::default(),
        }
    }

    async fn get_basic_plan_id(pool: &DbPool) -> i32 {
        sqlx::query_scalar!("SELECT id FROM plans WHERE name = 'basic'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn seed_user(pool: &DbPool, telegram_id: i64) -> i64 {
        sqlx::query_scalar!(
            "INSERT INTO users (telegram_id, username) VALUES ($1, 'testuser') RETURNING id",
            telegram_id,
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// A permanent subscription that is the user's current one (the user must not have one yet).
    async fn seed_subscription(pool: &DbPool, user_id: i64, plan_id: i32) {
        sqlx::query!(
            "INSERT INTO subscriptions (user_id, plan_id, starts_at, is_current) VALUES ($1, $2, NOW(), true)",
            user_id,
            plan_id,
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// Grant `plan_id` through the one real writer, superseding whatever the user holds.
    async fn grant(
        pool: &DbPool,
        user_id: i64,
        plan_id: i32,
        expires_at: Option<DateTime<Utc>>,
        source: SubscriptionSource,
    ) -> i64 {
        let mut tx = pool.begin().await.unwrap();
        let id = replace_active_subscription(&mut tx, user_id, plan_id, expires_at, source)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        id
    }

    /// The user's current subscription as `(id, is_active)`, straight from the view.
    async fn current(pool: &DbPool, user_id: i64) -> Option<(i64, bool)> {
        sqlx::query!(
            r#"SELECT id AS "id!", is_active AS "is_active!" FROM current_subscriptions WHERE user_id = $1"#,
            user_id
        )
        .fetch_optional(pool)
        .await
        .unwrap()
        .map(|r| (r.id, r.is_active))
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn has_active_subscription_follows_expiry(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 4242).await;
        assert!(!has_active_subscription(&pool, user_id).await.unwrap());

        // Expired (still the current row): does not count.
        let expired = grant(
            &pool,
            user_id,
            basic,
            Some(Utc::now() - Duration::days(1)),
            SubscriptionSource::AdminGrant,
        )
        .await;
        assert_eq!(current(&pool, user_id).await, Some((expired, false)));
        assert!(!has_active_subscription(&pool, user_id).await.unwrap());

        // Permanent (NULL expiry): counts.
        let permanent = grant(&pool, user_id, basic, None, SubscriptionSource::AdminGrant).await;
        assert_eq!(current(&pool, user_id).await, Some((permanent, true)));
        assert!(has_active_subscription(&pool, user_id).await.unwrap());
    }

    // ── generate_tunnel_config (pure, no DB) ──

    #[test]
    fn test_generate_wg_config() {
        let config = test_config();
        let result =
            generate_tunnel_config("PRIVATE_KEY", "10.200.0.5", &config.wireguard, "PUBLIC_KEY");

        assert!(result.contains("PrivateKey = PRIVATE_KEY"));
        assert!(result.contains("Address = 10.200.0.5/32"));
        assert!(result.contains("DNS = 8.8.8.8"));
        assert!(result.contains("PublicKey = PUBLIC_KEY"));
        assert!(result.contains("Endpoint = vpn.test.com:51820"));
        assert!(result.contains("AllowedIPs = 0.0.0.0/0, ::/0"));
        assert!(result.contains("PersistentKeepalive = 25"));
    }

    /// The `[amneziawg]` half of a test config, as `Config::parse` would settle it.
    fn test_awg_config() -> TunnelInterfaceConfig {
        TunnelInterfaceConfig {
            interface: "awg-test".into(),
            endpoint: "vpn.test.com:51821".into(),
            listen_port: None,
            client_subnet: "10.101.0.0/24".parse().unwrap(),
            server_ip: None,
            dns: vec!["1.1.1.1".into()],
            allowed_ips: "0.0.0.0/0, ::/0".into(),
            rate_limit: None,
            mtu: Some(1280),
            obfuscation: Some(AwgObfuscation::default()),
        }
    }

    #[test]
    fn test_generate_awg_config() {
        let cfg = generate_tunnel_config("PRIV", "10.101.0.5", &test_awg_config(), "AWGPUB");

        assert!(cfg.contains("PrivateKey = PRIV"));
        assert!(cfg.contains("Address = 10.101.0.5/32"));
        assert!(cfg.contains("MTU = 1280"));
        // No MTU line without one, whichever section the interface came from.
        let mut wireguard = test_config().wireguard;
        let wg = generate_tunnel_config("PRIV", "10.200.0.5", &wireguard, "PUB");
        assert!(!wg.contains("MTU ="));
        assert!(!wg.contains("Jc ="));
        // ...and the line, but still no obfuscation, when `[wireguard]` sets one.
        wireguard.mtu = Some(1380);
        let wg = generate_tunnel_config("PRIV", "10.200.0.5", &wireguard, "PUB");
        assert!(wg.contains("MTU = 1380"));
        assert!(!wg.contains("Jc ="));
        // AmneziaWG 2.0 obfuscation params present.
        assert!(cfg.contains("Jc = 6"));
        assert!(cfg.contains("S3 = 32")); // 2.0-only padding
        assert!(cfg.contains("H1 = 234567-345678"));
        assert!(cfg.contains("I1 = <b 0xc30000000108>"));
        // Empty signature slots are omitted.
        assert!(!cfg.contains("I2 ="));
        assert!(cfg.contains("PublicKey = AWGPUB"));
        assert!(cfg.contains("Endpoint = vpn.test.com:51821"));
        assert!(cfg.contains("PersistentKeepalive = 25"));
    }

    #[test]
    fn test_generate_wg_config_multiple_dns() {
        let mut config = test_config();
        config.wireguard.dns = vec!["8.8.8.8".into(), "1.1.1.1".into()];
        let result = generate_tunnel_config("KEY", "10.0.0.2", &config.wireguard, "PUB");

        assert!(result.contains("DNS = 8.8.8.8, 1.1.1.1"));
    }

    // ── replace_active_subscription ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_replace_active_subscription_leaves_one_active(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;
        let standard = sqlx::query_scalar!("SELECT id FROM plans WHERE name = 'standard'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, basic).await; // permanent
        let second = grant(
            &pool,
            user_id,
            basic,
            Some(Utc::now() + Duration::days(7)),
            SubscriptionSource::Trial,
        )
        .await;

        let new_id = grant(
            &pool,
            user_id,
            standard,
            Some(Utc::now() + Duration::days(30)),
            SubscriptionSource::AdminGrant,
        )
        .await;

        let active = sqlx::query!(
            r#"SELECT id, plan_id, source AS "source: SubscriptionSource" FROM subscriptions
               WHERE user_id = $1 AND (expires_at IS NULL OR expires_at > NOW())"#,
            user_id
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, new_id);
        assert_eq!(active[0].plan_id, standard);
        assert_eq!(active[0].source, SubscriptionSource::AdminGrant);
        assert_eq!(current(&pool, user_id).await, Some((new_id, true)));

        // The superseded ones are closed and demoted, not deleted.
        let history = sqlx::query!(
            "SELECT id, is_current, expires_at <= NOW() AS \"ended!\" FROM subscriptions \
             WHERE user_id = $1 AND id <> $2",
            user_id,
            new_id,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().any(|h| h.id == second));
        assert!(history.iter().all(|h| !h.is_current && h.ended));
    }

    // ── one current subscription per user (migration 0017) ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_one_current_index_rejects_a_second_current_row(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, basic).await;

        let second = sqlx::query!(
            "INSERT INTO subscriptions (user_id, plan_id, starts_at, is_current) VALUES ($1, $2, NOW(), true)",
            user_id,
            basic,
        )
        .execute(&pool)
        .await;
        assert!(
            matches!(second, Err(sqlx::Error::Database(e)) if e.constraint() == Some("subscriptions_one_current"))
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_current_subscriptions_view_is_one_row_per_user(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;
        let alice = seed_user(&pool, 1).await;
        let bob = seed_user(&pool, 2).await;
        let carol = seed_user(&pool, 3).await; // never had one
        for _ in 0..3 {
            grant(&pool, alice, basic, None, SubscriptionSource::AdminGrant).await;
        }
        let bob_sub = grant(
            &pool,
            bob,
            basic,
            Some(Utc::now() - Duration::hours(1)),
            SubscriptionSource::Trial,
        )
        .await;

        let rows = sqlx::query!(
            r#"SELECT user_id AS "user_id!", id AS "id!", is_active AS "is_active!",
                      plan_name AS "plan_name!", max_peers AS "max_peers!"
               FROM current_subscriptions ORDER BY user_id"#
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].user_id, alice);
        assert!(rows[0].is_active);
        assert_eq!(rows[0].plan_name, "basic");
        assert_eq!(rows[0].max_peers, 1);
        assert_eq!(
            (rows[1].user_id, rows[1].id, rows[1].is_active),
            (bob, bob_sub, false)
        );
        assert!(current(&pool, carol).await.is_none());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_taster_twice_leaves_one_current(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;
        grant_taster_trial(&pool, user_id).await.unwrap();
        let (first, _) = current(&pool, user_id).await.unwrap();
        grant_taster_trial(&pool, user_id).await.unwrap();
        let (second, active) = current(&pool, user_id).await.unwrap();
        assert_ne!(first, second);
        assert!(active);

        let current_rows = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!" FROM subscriptions WHERE user_id = $1 AND is_current"#,
            user_id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(current_rows, 1);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_real_trial_supersedes_taster(pool: DbPool) {
        let res = create_credential_user(&pool, "dave", "password123")
            .await
            .unwrap();
        let (taster, true) = current(&pool, res.id).await.unwrap() else {
            panic!("taster must be current and active")
        };

        assert!(
            grant_real_trial_if_unused(&pool, res.id)
                .await
                .unwrap()
                .is_some()
        );
        let (trial, true) = current(&pool, res.id).await.unwrap() else {
            panic!("trial must be current and active")
        };
        assert_ne!(trial, taster);

        let rows = sqlx::query!(
            r#"SELECT id, source AS "source: SubscriptionSource", is_current,
                      expires_at <= NOW() AS "ended!"
               FROM subscriptions WHERE user_id = $1 ORDER BY id"#,
            res.id
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, taster);
        assert_eq!(rows[0].source, SubscriptionSource::Taster);
        assert!(!rows[0].is_current && rows[0].ended);
        assert_eq!(rows[1].id, trial);
        assert_eq!(rows[1].source, SubscriptionSource::Trial);
        assert!(rows[1].is_current && !rows[1].ended);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_purchase_supersedes_trial(pool: DbPool) {
        let standard = sqlx::query_scalar!("SELECT id FROM plans WHERE name = 'standard'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let user_id = seed_user(&pool, 11111).await;
        let trial = grant_real_trial_if_unused(&pool, user_id).await.unwrap();
        assert!(trial.is_some());

        let purchase = grant(
            &pool,
            user_id,
            standard,
            Some(Utc::now() + Duration::days(30)),
            SubscriptionSource::Purchase,
        )
        .await;
        assert_eq!(current(&pool, user_id).await, Some((purchase, true)));
        assert!(!sqlx::query_scalar!(
            r#"SELECT EXISTS(SELECT 1 FROM subscriptions WHERE user_id = $1 AND source = 'trial' AND is_current) AS "e!""#,
            user_id
        )
        .fetch_one(&pool)
        .await
        .unwrap());
    }

    /// Merge two accounts that each hold a current subscription; returns the survivor's id and
    /// what the view reports for it afterwards.
    async fn merge_with_subscriptions(
        pool: &DbPool,
        survivor_expires: Option<DateTime<Utc>>,
        husk_expires: Option<DateTime<Utc>>,
    ) -> (i64, i64, i64, Option<(i64, bool)>) {
        let basic = get_basic_plan_id(pool).await;
        let survivor = create_credential_user(pool, "merge_me", "password123")
            .await
            .unwrap();
        // The signup taster is replaced by the subscription under test.
        let survivor_sub = grant(
            pool,
            survivor.id,
            basic,
            survivor_expires,
            SubscriptionSource::AdminGrant,
        )
        .await;
        let husk = seed_user(pool, 99999).await;
        let husk_sub = grant(
            pool,
            husk,
            basic,
            husk_expires,
            SubscriptionSource::AdminGrant,
        )
        .await;

        assert!(
            merge_telegram_into_session(pool, survivor.id, husk)
                .await
                .unwrap()
        );
        (
            survivor_sub,
            husk_sub,
            survivor.id,
            current(pool, survivor.id).await,
        )
    }

    /// Every subscription of `user_id` that is not current has ended.
    async fn history_is_closed(pool: &DbPool, user_id: i64) -> bool {
        sqlx::query_scalar!(
            r#"SELECT NOT EXISTS(
                   SELECT 1 FROM subscriptions
                   WHERE user_id = $1 AND NOT is_current AND (expires_at IS NULL OR expires_at > NOW())
               ) AS "closed!""#,
            user_id
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_merge_keeps_the_later_expiring_subscription(pool: DbPool) {
        let now = Utc::now();
        // Husk's runs longer → it becomes the survivor's current one.
        let (survivor_sub, husk_sub, survivor, cur) = merge_with_subscriptions(
            &pool,
            Some(now + Duration::days(3)),
            Some(now + Duration::days(30)),
        )
        .await;
        assert_eq!(cur, Some((husk_sub, true)));
        assert!(history_is_closed(&pool, survivor).await);
        let _ = survivor_sub;
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_merge_keeps_the_survivors_subscription_when_it_runs_longer(pool: DbPool) {
        let now = Utc::now();
        let (survivor_sub, _husk_sub, survivor, cur) = merge_with_subscriptions(
            &pool,
            Some(now + Duration::days(30)),
            Some(now + Duration::days(3)),
        )
        .await;
        assert_eq!(cur, Some((survivor_sub, true)));
        assert!(history_is_closed(&pool, survivor).await);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_merge_permanent_subscription_wins(pool: DbPool) {
        let now = Utc::now();
        let (survivor_sub, _husk_sub, survivor, cur) =
            merge_with_subscriptions(&pool, None, Some(now + Duration::days(365))).await;
        assert_eq!(cur, Some((survivor_sub, true)));
        assert!(history_is_closed(&pool, survivor).await);

        // Only one current row exists, so nothing else can be reported as "the" subscription.
        let n = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "n!" FROM subscriptions WHERE user_id = $1 AND is_current"#,
            survivor
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 1);
    }

    // ── credential auth (login + password) ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_credential_user_and_login(pool: DbPool) {
        let res = create_credential_user(&pool, "Alice", "hunter2hunter")
            .await
            .unwrap();
        assert!(res.trial.is_none());
        assert_eq!(res.username.as_deref(), Some("Alice")); // display preserves case

        // Login is case-insensitive on the normalized uid.
        let uid = find_user_by_credential(&pool, "alice", "hunter2hunter")
            .await
            .unwrap();
        assert_eq!(uid, res.id);

        // Wrong password → InvalidCredentials.
        let err = find_user_by_credential(&pool, "alice", "wrongpass1")
            .await
            .unwrap_err();
        assert!(matches!(err, FloppaError::InvalidCredentials));

        // Unknown login → InvalidCredentials (not a distinct "not found").
        let err = find_user_by_credential(&pool, "nobody", "whatever1")
            .await
            .unwrap_err();
        assert!(matches!(err, FloppaError::InvalidCredentials));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_credential_user_duplicate_login(pool: DbPool) {
        create_credential_user(&pool, "bob", "password123")
            .await
            .unwrap();
        // Same login, different case → still taken.
        let err = create_credential_user(&pool, "BOB", "password123")
            .await
            .unwrap_err();
        assert!(matches!(err, FloppaError::CredentialTaken));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_credential_user_gets_taster_not_real_trial(pool: DbPool) {
        let res = create_credential_user(&pool, "carol", "password123")
            .await
            .unwrap();

        // The one-time real trial is NOT consumed (so it can be claimed later via Telegram link).
        let trial_used: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar!("SELECT trial_used_at FROM users WHERE id = $1", res.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(trial_used.is_none());

        // A taster subscription exists (read back through the enum).
        let sources: Vec<SubscriptionSource> = sqlx::query_scalar!(
            r#"SELECT source AS "source: SubscriptionSource" FROM subscriptions WHERE user_id = $1"#,
            res.id
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(sources, vec![SubscriptionSource::Taster]);

        // Now grant the real trial (as the Telegram-link path would) → succeeds once.
        assert!(
            grant_real_trial_if_unused(&pool, res.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            grant_real_trial_if_unused(&pool, res.id)
                .await
                .unwrap()
                .is_none()
        );

        let trial_count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM subscriptions WHERE user_id = $1 AND source = 'trial'",
            res.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(trial_count, Some(1));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_short_password_rejected(pool: DbPool) {
        let err = create_credential_user(&pool, "dave", "short")
            .await
            .unwrap_err();
        assert!(matches!(err, FloppaError::InvalidPassword(_)));
    }

    // ── Telegram link + merge ──

    /// Mint a link code for `user_id` the way `POST /me/link/telegram` does.
    async fn mint_link_code(pool: &DbPool, user_id: i64, code: &str) {
        sqlx::query!(
            "INSERT INTO telegram_link_codes (code, user_id, expires_at) \
             VALUES ($1, $2, NOW() + INTERVAL '10 minutes')",
            code,
            user_id,
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn link_code_state(pool: &DbPool, code: &str) -> (bool, Option<LinkCodeKind>) {
        let row = sqlx::query!(
            r#"SELECT consumed_at, kind AS "kind: LinkCodeKind" FROM telegram_link_codes WHERE code = $1"#,
            code
        )
        .fetch_one(pool)
        .await
        .unwrap();
        (row.consumed_at.is_some(), row.kind)
    }

    fn identity(telegram_id: i64) -> TelegramIdentity<'static> {
        TelegramIdentity {
            telegram_id,
            username: Some("tguser"),
            first_name: Some("Tg"),
            last_name: None,
            language: Some(Lang::Ru),
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn begin_telegram_link_attaches_and_grants_real_trial(pool: DbPool) {
        get_basic_plan_id(&pool).await;
        let user = create_credential_user(&pool, "newbie", "password123")
            .await
            .unwrap();
        mint_link_code(&pool, user.id, "code-1").await;

        let LinkStart::Attached { trial } = begin_telegram_link(&pool, "code-1", identity(55555))
            .await
            .unwrap()
        else {
            panic!("a live code and a free Telegram attach");
        };
        let trial = trial.expect("real trial granted");
        assert_eq!(trial.plan_display_name, "Basic");

        let row = sqlx::query!(
            r#"SELECT telegram_id, username, first_name, language AS "language: Lang"
               FROM users WHERE id = $1"#,
            user.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.telegram_id, Some(55555));
        // The credential login stays; only missing profile fields are filled in.
        assert_eq!(row.username.as_deref(), Some("newbie"));
        assert_eq!(row.first_name.as_deref(), Some("Tg"));
        assert_eq!(row.language, Some(Lang::Ru));

        let trial_count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM subscriptions WHERE user_id = $1 AND source = 'trial'",
            user.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(trial_count, Some(1));
        assert_eq!(
            link_code_state(&pool, "code-1").await,
            (true, Some(LinkCodeKind::Simple))
        );

        // The code is spent: a second Telegram cannot take the same account.
        assert_eq!(
            begin_telegram_link(&pool, "code-1", identity(66666))
                .await
                .unwrap(),
            LinkStart::InvalidCode
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn telegram_link_code_has_exactly_one_winner(pool: DbPool) {
        let user_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO users (username) VALUES ('link-target') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        mint_link_code(&pool, user_id, "one-time-code").await;

        let (first, second) = tokio::join!(
            begin_telegram_link(&pool, "one-time-code", identity(11111)),
            begin_telegram_link(&pool, "one-time-code", identity(22222)),
        );
        let outcomes = [first.unwrap(), second.unwrap()];
        let winners = outcomes
            .iter()
            .filter(|o| matches!(o, LinkStart::Attached { .. }))
            .count();
        assert_eq!(winners, 1, "{outcomes:?}");
        assert!(outcomes.contains(&LinkStart::InvalidCode), "{outcomes:?}");

        let telegram_id =
            sqlx::query_scalar!("SELECT telegram_id FROM users WHERE id = $1", user_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(matches!(telegram_id, Some(11111 | 22222)));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_begin_telegram_link_outcomes(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;
        let session = create_credential_user(&pool, "session_login", "password123")
            .await
            .unwrap();

        // Unknown and expired codes change nothing.
        assert_eq!(
            begin_telegram_link(&pool, "nope", identity(1))
                .await
                .unwrap(),
            LinkStart::InvalidCode
        );
        sqlx::query!(
            "INSERT INTO telegram_link_codes (code, user_id, expires_at) VALUES ('stale', $1, NOW() - INTERVAL '1 minute')",
            session.id
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            begin_telegram_link(&pool, "stale", identity(1))
                .await
                .unwrap(),
            LinkStart::InvalidCode
        );

        // A free Telegram is attached and gets the real trial.
        mint_link_code(&pool, session.id, "fresh").await;
        assert!(matches!(
            begin_telegram_link(&pool, "fresh", identity(1))
                .await
                .unwrap(),
            LinkStart::Attached { trial: Some(_) }
        ));

        // The same Telegram again, on a new code: nothing to do, code spent.
        mint_link_code(&pool, session.id, "again").await;
        assert_eq!(
            begin_telegram_link(&pool, "again", identity(1))
                .await
                .unwrap(),
            LinkStart::AlreadyLinked
        );
        assert_eq!(
            link_code_state(&pool, "again").await,
            (true, Some(LinkCodeKind::Simple))
        );

        // A Telegram owned by another account: describe both sides, spend nothing.
        let other = create_credential_user(&pool, "other_login", "password123")
            .await
            .unwrap();
        let husk = seed_user(&pool, 777).await;
        seed_subscription(&pool, husk, basic).await;
        sqlx::query!(
            "INSERT INTO app_installations (user_id, device_id) VALUES ($1, 'devX')",
            husk
        )
        .execute(&pool)
        .await
        .unwrap();
        mint_link_code(&pool, other.id, "merge-me").await;
        let LinkStart::MergeRequired(prompt) =
            begin_telegram_link(&pool, "merge-me", identity(777))
                .await
                .unwrap()
        else {
            panic!("expected a merge prompt");
        };
        assert_eq!(prompt.code, "merge-me");
        assert_eq!(prompt.survivor.id, other.id);
        assert_eq!(prompt.survivor.login.as_deref(), Some("other_login"));
        assert_eq!(prompt.survivor.devices, 0);
        assert_eq!(prompt.husk.id, husk);
        assert_eq!(prompt.husk.login, None);
        assert_eq!(prompt.husk.devices, 1);
        assert_eq!(prompt.husk.plan.as_deref(), Some("Basic"));
        assert_eq!(link_code_state(&pool, "merge-me").await, (false, None));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_confirm_telegram_merge_outcomes(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;

        // Merged: the husk is gone, the survivor owns the Telegram, the code is spent as a merge.
        let survivor = create_credential_user(&pool, "survivor", "password123")
            .await
            .unwrap();
        let husk = seed_user(&pool, 4242).await;
        seed_subscription(&pool, husk, basic).await;
        mint_link_code(&pool, survivor.id, "merge").await;
        assert_eq!(
            confirm_telegram_merge(&pool, "merge", identity(4242))
                .await
                .unwrap(),
            MergeOutcome::Merged {
                survivor_id: survivor.id,
                husk_id: husk,
            }
        );
        let owner = sqlx::query_scalar!("SELECT id FROM users WHERE telegram_id = 4242")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(owner, survivor.id);
        assert_eq!(
            link_code_state(&pool, "merge").await,
            (true, Some(LinkCodeKind::Merge))
        );
        // A second tap on the same button finds the code spent.
        assert_eq!(
            confirm_telegram_merge(&pool, "merge", identity(4242))
                .await
                .unwrap(),
            MergeOutcome::InvalidCode
        );
        // A fresh code for the now-linked pair has nothing left to merge.
        mint_link_code(&pool, survivor.id, "linked").await;
        assert_eq!(
            confirm_telegram_merge(&pool, "linked", identity(4242))
                .await
                .unwrap(),
            MergeOutcome::AlreadyLinked
        );

        // The husk vanished between prompt and confirmation: attach instead of failing.
        let lonely = create_credential_user(&pool, "lonely", "password123")
            .await
            .unwrap();
        let gone = seed_user(&pool, 5151).await;
        mint_link_code(&pool, lonely.id, "gone").await;
        sqlx::query!("DELETE FROM users WHERE id = $1", gone)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            confirm_telegram_merge(&pool, "gone", identity(5151))
                .await
                .unwrap(),
            MergeOutcome::Attached { trial: Some(_) }
        ));
        assert_eq!(
            link_code_state(&pool, "gone").await,
            (true, Some(LinkCodeKind::Simple))
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_merge_telegram_into_session(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;

        // Survivor: the fresh credential account the user is logged into (no Telegram, taster only).
        let survivor = create_credential_user(&pool, "recover_me", "password123")
            .await
            .unwrap();
        let survivor_inst_a = sqlx::query_scalar!(
            "INSERT INTO app_installations (user_id, device_id) VALUES ($1, 'devA') RETURNING id",
            survivor.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        // Husk: the established Telegram account with a used trial, a subscription, peers, a payment,
        // and two installations — one sharing device 'devA' with the survivor (must dedup).
        let husk = seed_user(&pool, 99999).await;
        sqlx::query!(
            "UPDATE users SET trial_used_at = NOW(), is_admin = true WHERE id = $1",
            husk
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_subscription(&pool, husk, basic).await;
        let husk_inst_a = sqlx::query_scalar!(
            "INSERT INTO app_installations (user_id, device_id) VALUES ($1, 'devA') RETURNING id",
            husk
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query!(
            "INSERT INTO app_installations (user_id, device_id) VALUES ($1, 'devB')",
            husk
        )
        .execute(&pool)
        .await
        .unwrap();
        // A husk peer attached to the soon-to-be-deduped installation 'devA'.
        sqlx::query!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, installation_id) VALUES ($1, 'PUBKEYHUSK', '10.0.0.50', $2)",
            husk, husk_inst_a
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query!(
            "INSERT INTO payments (user_id, plan_id, amount, invoice_payload, status) VALUES ($1, $2, 100, 'payload-1', 'completed')",
            husk, basic
        )
        .execute(&pool)
        .await
        .unwrap();

        // The daemon learns about the survivor's new plan through this channel.
        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("subscription_changed").await.unwrap();

        let merged = merge_telegram_into_session(&pool, survivor.id, husk)
            .await
            .unwrap();
        assert!(merged);

        let notification = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv())
            .await
            .expect("merge must notify the daemon")
            .unwrap();
        assert_eq!(notification.payload(), survivor.id.to_string());

        // Husk row is gone.
        let husk_exists =
            sqlx::query_scalar!("SELECT EXISTS(SELECT 1 FROM users WHERE id = $1)", husk)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(husk_exists, Some(false));

        // Survivor now owns the Telegram id and is marked trial-used (no re-trialing), but does
        // NOT inherit the husk's admin flag.
        let row = sqlx::query!(
            "SELECT telegram_id, trial_used_at, is_admin FROM users WHERE id = $1",
            survivor.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.telegram_id, Some(99999));
        assert!(row.trial_used_at.is_some());
        assert!(!row.is_admin);

        // Payment survived and re-pointed (RESTRICT would have failed the delete otherwise).
        let payment_owner =
            sqlx::query_scalar!("SELECT user_id FROM payments WHERE invoice_payload = 'payload-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(payment_owner, survivor.id);

        // The husk peer re-pointed, and its installation was re-pointed to the survivor's 'devA'
        // (no FK violation, no duplicate (user_id, device_id)).
        let peer = sqlx::query!(
            "SELECT user_id, installation_id FROM peers WHERE public_key = 'PUBKEYHUSK'"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(peer.user_id, survivor.id);
        assert_eq!(peer.installation_id, Some(survivor_inst_a));

        // Survivor has both installations: its own 'devA' (deduped) and the moved 'devB'.
        let devices: Vec<String> = sqlx::query_scalar!(
            "SELECT device_id FROM app_installations WHERE user_id = $1 ORDER BY device_id",
            survivor.id
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(devices, vec!["devA".to_string(), "devB".to_string()]);
        let _ = husk_inst_a; // deduped away

        // Survivor holds both subscriptions (its taster + the husk's basic).
        let sub_count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM subscriptions WHERE user_id = $1",
            survivor.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(sub_count, Some(2));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_merge_same_device_same_protocol_keeps_survivor_peer(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;

        // Both accounts hold an active AmneziaWG peer on the same device 'devA' — the common
        // "connect first, link Telegram later" flow on one phone.
        let survivor = create_credential_user(&pool, "same_phone", "password123")
            .await
            .unwrap();
        let survivor_inst = sqlx::query_scalar!(
            "INSERT INTO app_installations (user_id, device_id) VALUES ($1, 'devA') RETURNING id",
            survivor.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let survivor_peer = sqlx::query_scalar!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status, installation_id, protocol) \
             VALUES ($1, 'PUBKEYSURV', '10.0.0.10', 'active', $2, 'amneziawg') RETURNING id",
            survivor.id,
            survivor_inst,
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let husk = seed_user(&pool, 99999).await;
        seed_subscription(&pool, husk, basic).await;
        let husk_inst = sqlx::query_scalar!(
            "INSERT INTO app_installations (user_id, device_id) VALUES ($1, 'devA') RETURNING id",
            husk
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let husk_peer = sqlx::query_scalar!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status, installation_id, protocol) \
             VALUES ($1, 'PUBKEYHUSK', '10.0.0.11', 'active', $2, 'amneziawg') RETURNING id",
            husk,
            husk_inst,
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let merged = merge_telegram_into_session(&pool, survivor.id, husk)
            .await
            .unwrap();
        assert!(merged);

        // Exactly one live peer remains for (devA, amneziawg): the survivor's own.
        let live: Vec<i64> = sqlx::query_scalar!(
            r#"SELECT id FROM peers
               WHERE installation_id = $1 AND protocol = 'amneziawg'
                 AND sync_status NOT IN ('removed', 'pending_remove')"#,
            survivor_inst
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(live, vec![survivor_peer]);

        // The husk's peer was handed to the daemon for removal (frees its IP), now owned by the
        // survivor and attached to the survivor's installation.
        let row = sqlx::query!(
            "SELECT user_id, installation_id, sync_status FROM peers WHERE id = $1",
            husk_peer
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.user_id, survivor.id);
        assert_eq!(row.installation_id, Some(survivor_inst));
        assert_eq!(row.sync_status, "pending_remove");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_merge_aborts_when_survivor_already_linked(pool: DbPool) {
        // Survivor already has a Telegram (race) → merge is a no-op returning false.
        let survivor = seed_user(&pool, 111).await;
        let husk = seed_user(&pool, 222).await;
        let merged = merge_telegram_into_session(&pool, survivor, husk)
            .await
            .unwrap();
        assert!(!merged);
        // Both rows still exist, untouched.
        let count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM users WHERE id IN ($1, $2)",
            survivor,
            husk
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, Some(2));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_set_credential_for_existing_user(pool: DbPool) {
        // A Telegram user sets a backup login+password.
        let tg_user = seed_user(&pool, 7001).await;
        set_credential_for_user(&pool, tg_user, "backup_login", "password123")
            .await
            .unwrap();
        assert_eq!(
            find_user_by_credential(&pool, "backup_login", "password123")
                .await
                .unwrap(),
            tg_user
        );

        // Changing it (upsert on user_id) replaces password + login.
        set_credential_for_user(&pool, tg_user, "backup_login", "newpassword9")
            .await
            .unwrap();
        assert!(
            find_user_by_credential(&pool, "backup_login", "password123")
                .await
                .is_err()
        );
        assert_eq!(
            find_user_by_credential(&pool, "backup_login", "newpassword9")
                .await
                .unwrap(),
            tg_user
        );

        // Another user can't take the same login.
        let other = seed_user(&pool, 7002).await;
        let err = set_credential_for_user(&pool, other, "backup_login", "password123")
            .await
            .unwrap_err();
        assert!(matches!(err, FloppaError::CredentialTaken));
    }

    // ── upsert_user ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_upsert_new_user_grants_trial(pool: DbPool) {
        get_basic_plan_id(&pool).await;

        let result = upsert_user(
            &pool,
            12345,
            Some("alice"),
            TelegramProfile {
                first_name: Some("Alice"),
                last_name: Some("Smith"),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

        assert!(result.trial.is_some());
        assert_eq!(result.username.as_deref(), Some("alice"));
        assert_eq!(result.first_name.as_deref(), Some("Alice"));
        assert!(!result.is_admin);

        // Verify subscription was created
        let sub_count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM subscriptions WHERE user_id = $1",
            result.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(sub_count, Some(1));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_upsert_existing_user_no_trial(pool: DbPool) {
        get_basic_plan_id(&pool).await;

        // First call — grants trial
        let first = upsert_user(
            &pool,
            12345,
            Some("alice"),
            TelegramProfile::default(),
            false,
        )
        .await
        .unwrap();
        assert!(first.trial.is_some());

        // Second call — no trial
        let second = upsert_user(
            &pool,
            12345,
            Some("alice2"),
            TelegramProfile::default(),
            false,
        )
        .await
        .unwrap();
        assert!(second.trial.is_none());
        assert_eq!(second.username.as_deref(), Some("alice2"));
        assert_eq!(second.id, first.id);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_upsert_preserves_existing_profile_fields(pool: DbPool) {
        get_basic_plan_id(&pool).await;

        upsert_user(
            &pool,
            12345,
            Some("alice"),
            TelegramProfile {
                first_name: Some("Alice"),
                last_name: Some("Smith"),
                photo_url: Some("https://photo.url"),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

        // Update with None fields — should preserve existing
        let result = upsert_user(
            &pool,
            12345,
            Some("alice"),
            TelegramProfile::default(),
            false,
        )
        .await
        .unwrap();

        assert_eq!(result.first_name.as_deref(), Some("Alice"));
        assert_eq!(result.last_name.as_deref(), Some("Smith"));
        assert_eq!(result.photo_url.as_deref(), Some("https://photo.url"));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_upsert_records_language_but_never_overrides_a_choice(pool: DbPool) {
        get_basic_plan_id(&pool).await;

        // First contact: Telegram says the client runs in Russian → stored, so background
        // notifications (which only read users.language) come out localised.
        let ru = TelegramProfile {
            language: Some(Lang::Ru),
            ..Default::default()
        };
        let user = upsert_user(&pool, 12345, Some("alice"), ru, false)
            .await
            .unwrap();
        let stored = sqlx::query_scalar!("SELECT language FROM users WHERE id = $1", user.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored.as_deref(), Some("ru"));

        // The user explicitly switches to English in the bot; a later login from a Russian
        // client must not flip it back, and a client without a language must not clear it.
        sqlx::query!("UPDATE users SET language = 'en' WHERE id = $1", user.id)
            .execute(&pool)
            .await
            .unwrap();
        for profile in [
            TelegramProfile {
                language: Some(Lang::Ru),
                ..Default::default()
            },
            TelegramProfile::default(),
        ] {
            upsert_user(&pool, 12345, Some("alice"), profile, false)
                .await
                .unwrap();
            let stored = sqlx::query_scalar!("SELECT language FROM users WHERE id = $1", user.id)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(stored.as_deref(), Some("en"));
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_upsert_without_username_keeps_existing(pool: DbPool) {
        get_basic_plan_id(&pool).await;

        // A credential account that later linked Telegram keeps its login as `username`; a
        // /start from a Telegram profile without a public @username must not wipe it.
        let user = create_credential_user(&pool, "MyLogin", "password123")
            .await
            .unwrap();
        sqlx::query!("UPDATE users SET telegram_id = 4242 WHERE id = $1", user.id)
            .execute(&pool)
            .await
            .unwrap();

        let result = upsert_user(&pool, 4242, None, TelegramProfile::default(), false)
            .await
            .unwrap();
        assert_eq!(result.id, user.id);
        assert_eq!(result.username.as_deref(), Some("MyLogin"));

        // A real Telegram username still replaces it.
        let result = upsert_user(
            &pool,
            4242,
            Some("tg_name"),
            TelegramProfile::default(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.username.as_deref(), Some("tg_name"));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_upsert_admin_flag_only_increases(pool: DbPool) {
        get_basic_plan_id(&pool).await;

        let r1 = upsert_user(&pool, 12345, Some("u"), TelegramProfile::default(), false)
            .await
            .unwrap();
        assert!(!r1.is_admin);

        let r2 = upsert_user(&pool, 12345, Some("u"), TelegramProfile::default(), true)
            .await
            .unwrap();
        assert!(r2.is_admin);

        // Calling with false should NOT revoke admin
        let r3 = upsert_user(&pool, 12345, Some("u"), TelegramProfile::default(), false)
            .await
            .unwrap();
        assert!(r3.is_admin);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_upsert_no_basic_plan_no_trial(pool: DbPool) {
        // Remove migration-seeded basic plan
        sqlx::query!("DELETE FROM plans WHERE name = 'basic'")
            .execute(&pool)
            .await
            .unwrap();

        let result = upsert_user(&pool, 12345, Some("u"), TelegramProfile::default(), false)
            .await
            .unwrap();
        assert!(result.trial.is_none());

        // The one-time trial must not be burned when nothing was granted.
        let trial_used_at =
            sqlx::query_scalar!("SELECT trial_used_at FROM users WHERE id = $1", result.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(trial_used_at.is_none());
    }

    // ── allocate_ip ──

    fn net(s: &str) -> Ipv4Network {
        s.parse().unwrap()
    }

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_allocate_ip_first_ip(pool: DbPool) {
        let got = allocate_ip(&pool, net("10.200.0.0/24"), &[ip("10.200.0.1")])
            .await
            .unwrap();
        assert_eq!(got, ip("10.200.0.2")); // skips .0 (network) and .1 (server)
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_allocate_ip_reserves_configured_server_ip(pool: DbPool) {
        // Server sits on .1 by default, but an operator may put it elsewhere; the allocator must
        // never hand the server's own address to a client.
        let got = allocate_ip(&pool, net("10.200.0.0/24"), &[ip("10.200.0.2")])
            .await
            .unwrap();
        assert_eq!(got, ip("10.200.0.1"));

        // A subnet whose ip part is not the network address still allocates from the network.
        let got = allocate_ip(&pool, net("10.200.0.7/24"), &[ip("10.200.0.1")])
            .await
            .unwrap();
        assert_eq!(got, ip("10.200.0.2"));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_peer_skips_configured_server_ip(pool: DbPool) {
        let mut config = test_config();
        config.wireguard.server_ip = Some(ip("10.200.0.2"));
        let ctx = test_ctx(&pool, &config);
        let plan_id = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, plan_id).await;

        let result = create_peer(&ctx, user_id, wg_opts()).await.unwrap();
        assert_eq!(result.assigned_ip, "10.200.0.1");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_allocate_ip_skips_assigned(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;

        // Manually insert a peer with .2
        sqlx::query!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status) VALUES ($1, 'key1', '10.200.0.2', 'active')",
            user_id,
        )
        .execute(&pool)
        .await
        .unwrap();

        let got = allocate_ip(&pool, net("10.200.0.0/24"), &[ip("10.200.0.1")])
            .await
            .unwrap();
        assert_eq!(got, ip("10.200.0.3"));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_allocate_ip_reuses_removed(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;

        sqlx::query!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status) VALUES ($1, 'key1', '10.200.0.2', 'removed')",
            user_id,
        )
        .execute(&pool)
        .await
        .unwrap();

        let got = allocate_ip(&pool, net("10.200.0.0/24"), &[ip("10.200.0.1")])
            .await
            .unwrap();
        assert_eq!(got, ip("10.200.0.2")); // removed peer's IP is reusable
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_allocate_ip_subnet_full(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;

        // /30 subnet: 4 IPs total, skip .0 (network), .1 (gateway), .3 (broadcast) → only .2 usable
        sqlx::query!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status) VALUES ($1, 'key1', '10.200.0.2', 'active')",
            user_id,
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = allocate_ip(&pool, net("10.200.0.0/30"), &[ip("10.200.0.1")]).await;
        assert!(matches!(result, Err(FloppaError::NoAvailableIps)));
    }

    // ── create_peer ──

    /// A standalone WireGuard peer — `test_config()` has no [amneziawg] section.
    fn wg_opts() -> CreatePeerOptions {
        CreatePeerOptions {
            installation_id: None,
            protocol: Protocol::WireGuard,
        }
    }

    #[test]
    fn default_peer_options_are_standalone_amneziawg() {
        let opts = CreatePeerOptions::default();
        assert_eq!(opts.installation_id, None);
        assert_eq!(opts.protocol, Protocol::AmneziaWg);
    }

    fn test_ctx<'a>(pool: &'a DbPool, config: &'a Config) -> CreatePeerContext<'a> {
        static ENCRYPTION_KEY: [u8; 32] = [0x42u8; 32];
        CreatePeerContext {
            pool,
            config,
            encryption_key: &ENCRYPTION_KEY,
            wg_public_key: "dGVzdC1wdWJsaWMta2V5LWJhc2U2NC1lbmNvZGVkMTI=",
            awg_public_key: None,
        }
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_peer_success(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);

        let plan_id = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, plan_id).await;

        let result = create_peer(&ctx, user_id, wg_opts()).await.unwrap();

        assert_eq!(result.assigned_ip, "10.200.0.2");
        assert!(!result.private_key_plaintext.is_empty());
        assert!(result.config.contains("[Interface]"));
        assert!(result.config.contains("[Peer]"));

        // Verify peer in DB — decoded through the enum, so the stored form is the enum's form.
        let row = sqlx::query!(
            r#"SELECT sync_status AS "sync_status: PeerSyncStatus", protocol AS "protocol: Protocol"
               FROM peers WHERE id = $1"#,
            result.id
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.sync_status, PeerSyncStatus::PendingAdd);
        assert_eq!(row.protocol, Protocol::WireGuard);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_enum_columns_are_check_constrained(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;
        let bad_status = sqlx::query!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status) VALUES ($1, 'k', '10.0.0.2', 'pending')",
            user_id,
        )
        .execute(&pool)
        .await;
        assert!(
            matches!(bad_status, Err(sqlx::Error::Database(e)) if e.constraint() == Some("peers_sync_status_check"))
        );

        let bad_protocol = sqlx::query!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, protocol) VALUES ($1, 'k', '10.0.0.2', 'vless')",
            user_id,
        )
        .execute(&pool)
        .await;
        assert!(
            matches!(bad_protocol, Err(sqlx::Error::Database(e)) if e.constraint() == Some("peers_protocol_check"))
        );

        let plan_id = get_basic_plan_id(&pool).await;
        let bad_source = sqlx::query!(
            "INSERT INTO subscriptions (user_id, plan_id, starts_at, source) VALUES ($1, $2, NOW(), 'gift')",
            user_id,
            plan_id,
        )
        .execute(&pool)
        .await;
        assert!(
            matches!(bad_source, Err(sqlx::Error::Database(e)) if e.constraint() == Some("subscriptions_source_check"))
        );
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_peer_no_subscription(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);
        let user_id = seed_user(&pool, 11111).await;

        let result = create_peer(&ctx, user_id, wg_opts()).await;
        assert!(matches!(result, Err(FloppaError::NoActiveSubscription)));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_peer_limit_reached(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);

        // Plan with max_peers=1
        let plan_id = sqlx::query_scalar!(
            "INSERT INTO plans (name, display_name, max_peers) VALUES ('limited', 'Limited', 1) RETURNING id"
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, plan_id).await;

        // Create first peer (should succeed)
        create_peer(&ctx, user_id, wg_opts()).await.unwrap();

        // Second peer should fail
        let result = create_peer(&ctx, user_id, wg_opts()).await;
        assert!(matches!(
            result,
            Err(FloppaError::PeerLimitReached { current: 1, max: 1 })
        ));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_per_device_slot_allows_second_protocol(pool: DbPool) {
        // AmneziaWG-enabled config so the AWG peer can be created.
        let mut config = test_config();
        config.amneziawg = Some(test_awg_config());
        static KEY: [u8; 32] = [0x42u8; 32];
        let ctx = CreatePeerContext {
            pool: &pool,
            config: &config,
            encryption_key: &KEY,
            wg_public_key: "dGVzdC1wdWJsaWMta2V5LWJhc2U2NC1lbmNvZGVkMTI=",
            awg_public_key: Some("dGVzdC1wdWJsaWMta2V5LWJhc2U2NC1lbmNvZGVkMTI="),
        };

        // max_peers = 1 (one device slot).
        let plan_id = sqlx::query_scalar!(
            "INSERT INTO plans (name, display_name, max_peers) VALUES ('limited', 'Limited', 1) RETURNING id"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let user_id = seed_user(&pool, 22222).await;
        seed_subscription(&pool, user_id, plan_id).await;

        let inst = upsert_installation(&pool, user_id, "dev-1", None, None, None)
            .await
            .unwrap();

        // WireGuard peer for the device → consumes the single slot.
        create_peer(
            &ctx,
            user_id,
            CreatePeerOptions {
                installation_id: Some(inst.id),
                protocol: Protocol::WireGuard,
            },
        )
        .await
        .unwrap();

        // AmneziaWG peer for the SAME device → allowed despite max_peers=1 (same slot).
        create_peer(
            &ctx,
            user_id,
            CreatePeerOptions {
                installation_id: Some(inst.id),
                protocol: Protocol::AmneziaWg,
            },
        )
        .await
        .unwrap();

        // A standalone exported config (no installation) now exceeds the limit.
        let result = create_peer(&ctx, user_id, wg_opts()).await;
        assert!(matches!(
            result,
            Err(FloppaError::PeerLimitReached { current: 1, max: 1 })
        ));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn foldfin_grant_counts_toward_wireguard_device_quota(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);
        // This isolated fixture needs Foldfin access so the test reaches the device quota check.
        let plan: i32 = sqlx::query_scalar(
            "INSERT INTO plans(name,display_name,max_peers,foldfin_enabled) VALUES('ff-quota','Quota',1,true) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let user = seed_user(&pool, 48218).await;
        seed_subscription(&pool, user, plan).await;
        let node=serde_json::from_value(serde_json::json!({"endpoints":["localhost:443"],"server_name":"localhost","ipv4_pool":"10.33.0.0/24","routes":["0.0.0.0/0"],"dns":["1.1.1.1"]})).unwrap();
        crate::foldfin::register_node(&pool, "europe", &node)
            .await
            .unwrap();
        let inst = upsert_installation(&pool, user, "foldfin-first", None, None, None)
            .await
            .unwrap();
        let session = create_session(&pool, user, crate::SessionKind::Credential)
            .await
            .unwrap();
        bind_session_installation(&pool, session, user, inst.id, None)
            .await
            .unwrap();
        crate::foldfin::issue(&pool, user, session, false)
            .await
            .unwrap();
        create_peer(
            &ctx,
            user,
            CreatePeerOptions {
                installation_id: Some(inst.id),
                protocol: Protocol::WireGuard,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            create_peer(&ctx, user, wg_opts()).await,
            Err(FloppaError::PeerLimitReached { current: 1, max: 1 })
        ));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_peer_with_installation(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);

        let plan_id = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, plan_id).await;

        let installation = upsert_installation(
            &pool,
            user_id,
            "test-device-uuid",
            Some("Pixel 9"),
            Some("android"),
            None,
        )
        .await
        .unwrap();

        let options = CreatePeerOptions {
            installation_id: Some(installation.id),
            protocol: Protocol::WireGuard,
        };

        let result = create_peer(&ctx, user_id, options).await.unwrap();

        let row = sqlx::query!("SELECT installation_id FROM peers WHERE id = $1", result.id)
            .fetch_one(&pool)
            .await
            .unwrap();

        assert_eq!(row.installation_id, Some(installation.id));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_peer_rejects_foreign_installation(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);
        let plan_id = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 11111).await;
        let other_user_id = seed_user(&pool, 22222).await;
        seed_subscription(&pool, user_id, plan_id).await;

        let foreign = upsert_installation(&pool, other_user_id, "foreign-device", None, None, None)
            .await
            .unwrap();

        let result = create_peer(
            &ctx,
            user_id,
            CreatePeerOptions {
                installation_id: Some(foreign.id),
                protocol: Protocol::WireGuard,
            },
        )
        .await;

        assert!(matches!(
            result,
            Err(FloppaError::InvalidInstallation(id)) if id == foreign.id
        ));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_peer_rejects_duplicate_installation_protocol(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);
        let plan_id = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, plan_id).await;
        let installation = upsert_installation(&pool, user_id, "dev-1", None, None, None)
            .await
            .unwrap();

        let options = || CreatePeerOptions {
            installation_id: Some(installation.id),
            protocol: Protocol::WireGuard,
        };
        create_peer(&ctx, user_id, options()).await.unwrap();
        let result = create_peer(&ctx, user_id, options()).await;

        assert!(matches!(
            result,
            Err(FloppaError::PeerAlreadyExists {
                installation_id,
                protocol: "wireguard",
            }) if installation_id == installation.id
        ));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_concurrent_peer_creation_allocates_distinct_ips(pool: DbPool) {
        let config = test_config();
        let ctx = test_ctx(&pool, &config);
        let plan_id = get_basic_plan_id(&pool).await;
        let user_a = seed_user(&pool, 11111).await;
        let user_b = seed_user(&pool, 22222).await;
        seed_subscription(&pool, user_a, plan_id).await;
        seed_subscription(&pool, user_b, plan_id).await;

        let (peer_a, peer_b) = tokio::join!(
            create_peer(&ctx, user_a, wg_opts()),
            create_peer(&ctx, user_b, wg_opts()),
        );
        let peer_a = peer_a.unwrap();
        let peer_b = peer_b.unwrap();

        assert_ne!(peer_a.assigned_ip, peer_b.assigned_ip);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_create_awg_peer_without_server_key_writes_nothing(pool: DbPool) {
        let mut config = test_config();
        config.amneziawg = Some(test_awg_config());
        // [amneziawg] is configured but the server has no awg_private_key → no public key.
        let ctx = test_ctx(&pool, &config);
        let plan_id = get_basic_plan_id(&pool).await;
        let user_id = seed_user(&pool, 11111).await;
        seed_subscription(&pool, user_id, plan_id).await;

        let result = create_peer(
            &ctx,
            user_id,
            CreatePeerOptions {
                installation_id: None,
                protocol: Protocol::AmneziaWg,
            },
        )
        .await;
        assert!(matches!(result, Err(FloppaError::AmneziaWgNotConfigured)));

        // The check happens before the transaction: no orphan peer row for the daemon to serve.
        let peers = sqlx::query_scalar!("SELECT COUNT(*) FROM peers WHERE user_id = $1", user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(peers, Some(0));
    }

    // ── ensure_vless_uuid ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_ensure_vless_uuid_is_stable_and_race_free(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;

        // Two concurrent first calls agree on one UUID.
        let (a, b) = tokio::join!(
            ensure_vless_uuid(&pool, user_id),
            ensure_vless_uuid(&pool, user_id),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a, b);

        // Later calls return the stored one; the column holds its hyphenated text form.
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(ensure_vless_uuid(&mut *tx, user_id).await.unwrap(), a);
        tx.commit().await.unwrap();
        let stored = sqlx::query_scalar!("SELECT vless_uuid FROM users WHERE id = $1", user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored.as_deref(), Some(a.to_string().as_str()));

        // Unknown user → a database "no rows" error, not a minted UUID.
        assert!(matches!(
            ensure_vless_uuid(&pool, -1).await,
            Err(FloppaError::Database(sqlx::Error::RowNotFound))
        ));
    }

    // ── release_installation_peers ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_release_installation_peers_queues_live_and_detaches_all(pool: DbPool) {
        let user = seed_user(&pool, 11111).await;
        let inst = upsert_installation(&pool, user, "dev-1", None, None, None)
            .await
            .unwrap()
            .id;
        let insert = |key: &'static str, ip: &'static str, status: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar!(
                    "INSERT INTO peers (user_id, installation_id, public_key, assigned_ip, \
                     sync_status) VALUES ($1, $2, $3, $4, $5) RETURNING id",
                    user,
                    inst,
                    key,
                    ip,
                    status,
                )
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        let active = insert("k-active", "10.0.0.2", "active").await;
        let removed = insert("k-removed", "10.0.0.3", "removed").await;

        let mut tx = pool.begin().await.unwrap();
        assert_eq!(release_installation_peers(&mut tx, inst).await.unwrap(), 1);
        sqlx::query!("DELETE FROM app_installations WHERE id = $1", inst)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let rows = sqlx::query!(
            r#"SELECT id, sync_status AS "s: PeerSyncStatus", installation_id
               FROM peers WHERE user_id = $1 ORDER BY id"#,
            user
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows[0].id, active);
        assert_eq!(rows[0].s, PeerSyncStatus::PendingRemove);
        assert_eq!(rows[1].id, removed);
        assert_eq!(rows[1].s, PeerSyncStatus::Removed);
        assert!(rows.iter().all(|r| r.installation_id.is_none()));
    }

    // ── mark_peer_for_removal ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_mark_peer_for_removal_transitions(pool: DbPool) {
        let owner = seed_user(&pool, 11111).await;
        let stranger = seed_user(&pool, 22222).await;
        let insert = |key: &'static str, ip: &'static str, status: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar!(
                    "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status) \
                     VALUES ($1, $2, $3, $4) RETURNING id",
                    owner,
                    key,
                    ip,
                    status,
                )
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        let active = insert("k-active", "10.0.0.2", "active").await;
        let pending_add = insert("k-pending", "10.0.0.3", "pending_add").await;
        let removed = insert("k-removed", "10.0.0.4", "removed").await;

        // Wrong owner → untouched.
        assert!(
            !mark_peer_for_removal(&pool, active, Some(stranger))
                .await
                .unwrap()
        );
        // Right owner → pending_remove; a second call is a no-op.
        assert!(
            mark_peer_for_removal(&pool, active, Some(owner))
                .await
                .unwrap()
        );
        assert!(
            !mark_peer_for_removal(&pool, active, Some(owner))
                .await
                .unwrap()
        );
        // Admin path (no owner) also covers peers the daemon has not added yet.
        assert!(
            mark_peer_for_removal(&pool, pending_add, None)
                .await
                .unwrap()
        );
        // Already removed / unknown → nothing to do.
        assert!(!mark_peer_for_removal(&pool, removed, None).await.unwrap());
        assert!(!mark_peer_for_removal(&pool, -1, None).await.unwrap());

        let statuses: Vec<PeerSyncStatus> = sqlx::query_scalar!(
            r#"SELECT sync_status AS "s: PeerSyncStatus" FROM peers WHERE user_id = $1 ORDER BY id"#,
            owner
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            statuses,
            vec![
                PeerSyncStatus::PendingRemove,
                PeerSyncStatus::PendingRemove,
                PeerSyncStatus::Removed
            ]
        );
    }

    // ── find_peer_by_device_id ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_find_peer_by_device_id_found(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;

        let installation = upsert_installation(&pool, user_id, "dev-123", None, None, None)
            .await
            .unwrap();

        let peer_id = sqlx::query_scalar!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status, installation_id) VALUES ($1, 'key1', '10.0.0.2', 'active', $2) RETURNING id",
            user_id,
            installation.id,
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let result = find_peer_by_device_id(&pool, user_id, "dev-123", Protocol::AmneziaWg)
            .await
            .unwrap()
            .expect("peer found");
        assert_eq!(result.id, peer_id);
        assert_eq!(result.device_id, "dev-123");
        assert_eq!(result.sync_status, PeerSyncStatus::Active);
        assert_eq!(result.protocol, Protocol::AmneziaWg);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_find_peer_by_device_id_not_found(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;

        let result = find_peer_by_device_id(&pool, user_id, "nonexistent", Protocol::AmneziaWg)
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn test_find_peer_by_device_id_ignores_removed(pool: DbPool) {
        let user_id = seed_user(&pool, 11111).await;

        let installation = upsert_installation(&pool, user_id, "dev-123", None, None, None)
            .await
            .unwrap();

        sqlx::query!(
            "INSERT INTO peers (user_id, public_key, assigned_ip, sync_status, installation_id) VALUES ($1, 'key1', '10.0.0.2', 'removed', $2)",
            user_id,
            installation.id,
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = find_peer_by_device_id(&pool, user_id, "dev-123", Protocol::AmneziaWg)
            .await
            .unwrap();
        assert!(result.is_none());
    }

    // ── resolve_subscription_expires ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_resolve_subscription_expires(pool: DbPool) {
        let basic = get_basic_plan_id(&pool).await;
        let basic_trial_minutes =
            sqlx::query_scalar!("SELECT trial_minutes FROM plans WHERE id = $1", basic)
                .fetch_one(&pool)
                .await
                .unwrap()
                .expect("seeded basic plan has a trial");
        let no_trial = sqlx::query_scalar!(
            "INSERT INTO plans (name, display_name, max_peers) VALUES ('flat', 'Flat', 1) RETURNING id"
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let now = Utc::now();
        let resolve = |plan: i32, term: SubscriptionTerm| {
            let pool = pool.clone();
            async move { resolve_subscription_expires(&pool, plan, term, now).await }
        };

        assert_eq!(
            resolve(basic, SubscriptionTerm::Days(3)).await.unwrap(),
            Some(now + Duration::days(3))
        );
        assert_eq!(
            resolve(basic, SubscriptionTerm::PlanDefault).await.unwrap(),
            Some(now + Duration::minutes(i64::from(basic_trial_minutes)))
        );
        assert_eq!(
            resolve(basic, SubscriptionTerm::Permanent).await.unwrap(),
            None
        );
        assert!(matches!(
            resolve(no_trial, SubscriptionTerm::PlanDefault).await,
            Err(SubscriptionTermError::NoDuration)
        ));
        // The plan is validated for every term, not just PlanDefault.
        assert!(matches!(
            resolve(-1, SubscriptionTerm::Permanent).await,
            Err(SubscriptionTermError::PlanNotFound(-1))
        ));
        // A huge day count is an error, not a panic.
        assert!(matches!(
            resolve(basic, SubscriptionTerm::Days(u32::MAX)).await,
            Err(SubscriptionTermError::DurationOutOfRange)
        ));
    }

    // ── VLESS UUID ──

    #[sqlx::test(migrations = "../migrations")]
    async fn test_rotate_vless_uuid_only_rotates_existing(pool: DbPool) {
        let user = seed_user(&pool, 11111).await;
        assert!(rotate_vless_uuid(&pool, user).await.unwrap().is_none());
        assert!(rotate_vless_uuid(&pool, -1).await.unwrap().is_none());

        let first = ensure_vless_uuid(&pool, user).await.unwrap();
        let rotated = rotate_vless_uuid(&pool, user)
            .await
            .unwrap()
            .expect("user has a uuid to rotate");
        assert_ne!(first, rotated);
        assert_eq!(ensure_vless_uuid(&pool, user).await.unwrap(), rotated);
    }

    // ── Sessions ──

    async fn session_state(pool: &DbPool, id: Uuid) -> Option<bool> {
        sqlx::query_scalar!(
            r#"SELECT revoked_at IS NOT NULL AS "revoked!" FROM sessions WHERE id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    async fn tokens_valid_after(pool: &DbPool, user: i64) -> Option<DateTime<Utc>> {
        sqlx::query_scalar!("SELECT tokens_valid_after FROM users WHERE id = $1", user)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn revoke_sessions_except_keeps_only_the_caller(pool: DbPool) {
        let user = seed_user(&pool, 5001).await;
        let other = seed_user(&pool, 5002).await;
        let phone = create_session(&pool, user, SessionKind::DeepLink)
            .await
            .unwrap();
        let laptop = create_session(&pool, user, SessionKind::DeepLink)
            .await
            .unwrap();
        let browser = create_session(&pool, user, SessionKind::TelegramWidget)
            .await
            .unwrap();
        let foreign = create_session(&pool, other, SessionKind::Credential)
            .await
            .unwrap();
        assert!(tokens_valid_after(&pool, user).await.is_none());

        // Password change from the phone: everything else goes, the phone stays.
        assert_eq!(
            revoke_sessions_except(&pool, user, Some(phone))
                .await
                .unwrap(),
            2
        );
        assert_eq!(session_state(&pool, phone).await, Some(false));
        assert_eq!(session_state(&pool, laptop).await, Some(true));
        assert_eq!(session_state(&pool, browser).await, Some(true));
        assert_eq!(session_state(&pool, foreign).await, Some(false));
        let cutoff = tokens_valid_after(&pool, user)
            .await
            .expect("legacy cutoff set");
        // Against the database's clock, which wrote the cutoff with NOW(): the test process can
        // run on another host, and a few milliseconds of skew between the two made the local
        // clock read as earlier than a cutoff that was already in the past.
        let db_now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(cutoff <= db_now);
        assert!(tokens_valid_after(&pool, other).await.is_none());

        let listed = list_sessions(&pool, user, Duration::days(1)).await.unwrap();
        assert_eq!(listed.iter().map(|s| s.id).collect::<Vec<_>>(), vec![phone]);
        assert_eq!(listed[0].kind, SessionKind::DeepLink);

        // "Log out everywhere": the caller's own session included.
        assert_eq!(revoke_sessions_except(&pool, user, None).await.unwrap(), 1);
        assert_eq!(session_state(&pool, phone).await, Some(true));
        assert!(
            list_sessions(&pool, user, Duration::days(1))
                .await
                .unwrap()
                .is_empty()
        );
        // Nothing left to revoke, but the cutoff still moves forward.
        assert_eq!(revoke_sessions_except(&pool, user, None).await.unwrap(), 0);
        assert!(tokens_valid_after(&pool, user).await.unwrap() >= cutoff);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn revoke_session_is_scoped_to_its_owner(pool: DbPool) {
        let user = seed_user(&pool, 5003).await;
        let other = seed_user(&pool, 5004).await;
        let mine = create_session(&pool, user, SessionKind::MiniApp)
            .await
            .unwrap();
        let theirs = create_session(&pool, other, SessionKind::MiniApp)
            .await
            .unwrap();

        assert!(!revoke_session(&pool, theirs, Some(user)).await.unwrap());
        assert!(!revoke_session(&pool, Uuid::new_v4(), None).await.unwrap());
        assert!(revoke_session(&pool, mine, Some(user)).await.unwrap());
        assert!(!revoke_session(&pool, mine, Some(user)).await.unwrap());
        // The admin path is not scoped.
        assert!(revoke_session(&pool, theirs, None).await.unwrap());
        // Single-session revocation leaves the legacy cutoff alone.
        assert!(tokens_valid_after(&pool, user).await.is_none());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn list_sessions_hides_idle_and_shows_the_bound_device(pool: DbPool) {
        let user = seed_user(&pool, 5005).await;
        let inst =
            upsert_installation(&pool, user, "dev-1", Some("Pixel 7"), Some("android"), None)
                .await
                .unwrap()
                .id;
        let live = create_session(&pool, user, SessionKind::DeepLink)
            .await
            .unwrap();
        let idle = create_session(&pool, user, SessionKind::DeepLink)
            .await
            .unwrap();
        bind_session_installation(&pool, live, user, inst, Some("android · Pixel 7"))
            .await
            .unwrap();
        // Binding is scoped to the owner: another user's session id is a no-op.
        let other = seed_user(&pool, 5006).await;
        let foreign = create_session(&pool, other, SessionKind::DeepLink)
            .await
            .unwrap();
        bind_session_installation(&pool, foreign, user, inst, None)
            .await
            .unwrap();
        sqlx::query!(
            "UPDATE sessions SET last_seen_at = NOW() - INTERVAL '3 days' WHERE id = $1",
            idle
        )
        .execute(&pool)
        .await
        .unwrap();

        let listed = list_sessions(&pool, user, Duration::days(2)).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, live);
        assert_eq!(listed[0].installation_id, Some(inst));
        assert_eq!(listed[0].device_name.as_deref(), Some("Pixel 7"));
        assert_eq!(listed[0].platform.as_deref(), Some("android"));
        assert_eq!(listed[0].label.as_deref(), Some("android · Pixel 7"));
        let foreign_row = list_sessions(&pool, other, Duration::days(2))
            .await
            .unwrap();
        assert!(foreign_row[0].installation_id.is_none());

        // `touch_session` brings an idle session back; a revoked one stays dead.
        touch_session(&pool, idle).await.unwrap();
        assert_eq!(
            list_sessions(&pool, user, Duration::days(2))
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(revoke_session(&pool, idle, None).await.unwrap());
        touch_session(&pool, idle).await.unwrap();
        assert_eq!(session_state(&pool, idle).await, Some(true));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn deleting_an_installation_revokes_its_sessions(pool: DbPool) {
        let user = seed_user(&pool, 5007).await;
        let inst = upsert_installation(&pool, user, "dev-1", None, None, None)
            .await
            .unwrap()
            .id;
        let bound = create_session(&pool, user, SessionKind::DeepLink)
            .await
            .unwrap();
        let unbound = create_session(&pool, user, SessionKind::TelegramWidget)
            .await
            .unwrap();
        bind_session_installation(&pool, bound, user, inst, None)
            .await
            .unwrap();

        let mut tx = pool.begin().await.unwrap();
        assert_eq!(
            revoke_installation_sessions(&mut *tx, inst).await.unwrap(),
            1
        );
        release_installation_peers(&mut tx, inst).await.unwrap();
        sqlx::query!("DELETE FROM app_installations WHERE id = $1", inst)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(session_state(&pool, bound).await, Some(true));
        assert_eq!(session_state(&pool, unbound).await, Some(false));
        // The FK is SET NULL, so the revoked row survives its installation for the audit trail.
        let inst_ref =
            sqlx::query_scalar!("SELECT installation_id FROM sessions WHERE id = $1", bound)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(inst_ref.is_none());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn merging_accounts_drops_the_husk_sessions_only(pool: DbPool) {
        let survivor = create_credential_user(&pool, "keeps_session", "password123")
            .await
            .unwrap()
            .id;
        let husk = seed_user(&pool, 5008).await;
        let survivor_session = create_session(&pool, survivor, SessionKind::Credential)
            .await
            .unwrap();
        let husk_session = create_session(&pool, husk, SessionKind::DeepLink)
            .await
            .unwrap();

        assert!(
            merge_telegram_into_session(&pool, survivor, husk)
                .await
                .unwrap()
        );

        assert_eq!(session_state(&pool, survivor_session).await, Some(false));
        assert_eq!(session_state(&pool, husk_session).await, None);
    }
}
