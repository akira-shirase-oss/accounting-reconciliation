//! R3 slice 3 (D-015, D-006, failure case 5): typed rules approved into immutable
//! versions, automatic exclusions applied at the flip, proposal-only re-evaluation,
//! and the period lock — close needs every line decided and every exception
//! acknowledged; reopening is owner-only with a reason and is itself a decision.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration tests: a panic is the failure report"
)]

mod common;

use std::fmt::Write as _;
use std::time::Duration;

use common::{import, import_documents, month_rows, rows, tenant};
use recon_db::matching::{self, Decided, DecidedLine, Start};
use recon_db::tenancy::Account;
use recon_db::testing::TestDb;
use recon_db::{imports, periods, review, rules};
use recon_domain::auth::Role;
use recon_domain::decision::{DecisionRecord, SubjectKind};
use recon_domain::line::{ActorKind, ExceptionKind, ExcludeReason};
use recon_domain::matching::{
    BalancedMatch, DocumentAllocation, LineAllocation, ScoreBreakdown, Tier,
};
use recon_domain::rule::{RuleAction, RulePredicate, TextMatch, TextOp};
use recon_domain::{ClientId, Currency, DocumentId, FirmId, ImportId, LineId, Money, UserId};
use serde_json::Value;
use sqlx::PgPool;
use time::Date;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(30);
const TX_TIMEOUT: Duration = Duration::from_secs(15);
const ENGINE: &str = "match-v1";

fn usd(minor: i64) -> Money {
    Money::new(minor, Currency::Usd).unwrap()
}

fn march() -> Date {
    Date::from_calendar_date(2026, time::Month::March, 1).unwrap()
}

/// A bare `proposed` match — RCM02 requires its decision in the same transaction.
async fn insert_match(pool: &PgPool, firm: FirmId, client: ClientId) -> Uuid {
    let mut tx = recon_db::decisions::DecisionTx::begin(pool, firm, client)
        .await
        .unwrap();
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO recon.matches (firm_id, client_id, tier, status, currency)
         VALUES ($1, $2, 't1', 'proposed', 'USD') RETURNING id",
    )
    .bind(firm.as_uuid())
    .bind(client.as_uuid())
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    recon_db::decisions::insert(
        &mut tx,
        firm,
        &recon_db::decisions::NewDecision {
            client,
            subject_kind: SubjectKind::Match,
            subject_id: id,
            from_state: None,
            to_state: "proposed",
            actor_kind: ActorKind::Person,
            actor_ref: "test",
            reason_code: "test",
            evidence: b"{}",
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

fn april() -> Date {
    Date::from_calendar_date(2026, time::Month::April, 1).unwrap()
}

/// `days.len()` rows of `-1.00` on the given days of `year`-`month`, each narrated
/// `tag` so a narration predicate can aim at them.
fn dated_rows(year: i32, month: u32, days: &[u32], tag: &str) -> String {
    let mut out = String::new();
    for (i, day) in days.iter().enumerate() {
        writeln!(
            out,
            "{year}-{month:02}-{day:02},,-1.00,USD,{tag} {i},REF-{year}{month:02}{day:02}-{i},Acme Ltd,"
        )
        .unwrap();
    }
    out
}

async fn owner(pool: &PgPool, firm: FirmId, tag: &str) -> UserId {
    recon_db::auth::create_user(
        pool,
        firm,
        &format!("{tag}@example.test"),
        tag,
        Role::Owner,
        None,
    )
    .await
    .unwrap()
}

/// A narration-contains-`BANK FEE` → exclude predicate pair.
fn fee_rule() -> (RulePredicate, RuleAction) {
    (
        RulePredicate {
            narration: Some(TextMatch {
                op: TextOp::Contains,
                value: "bank fee".to_owned(),
            }),
            ..RulePredicate::default()
        },
        RuleAction::Exclude {
            reason: "out_of_scope".to_owned(),
        },
    )
}

/// The line ids of `account`'s statement lines in `status`, oldest row first.
async fn lines_in(pool: &PgPool, account: &Account, status: &str) -> Vec<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM recon.statement_lines
          WHERE firm_id = $1 AND account_id = $2 AND status = $3 ORDER BY booking_date, row_no",
    )
    .bind(account.firm.as_uuid())
    .bind(account.id.as_uuid())
    .bind(status)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The parsed evidence of a decision.
fn evidence(d: &DecisionRecord) -> Value {
    serde_json::from_slice(&d.evidence).unwrap()
}

async fn start_job(db: &TestDb, account: &Account) -> matching::JobLease {
    let job = match matching::start(&db.pool, account.firm, account.client, LEASE, ENGINE)
        .await
        .unwrap()
    {
        Start::Created(l) | Start::Resumed(l) => l,
        Start::Busy { job } => panic!("the job {job} is busy"),
    };
    matching::snapshot(&db.pool, &job).await.unwrap();
    job
}

fn t1(line: LineId, doc: DocumentId, doc_amount: i64) -> DecidedLine {
    let amount = usd(-100);
    DecidedLine {
        seq: 1,
        line,
        outcome: Decided::Matched {
            tier: Tier::T1,
            matched: BalancedMatch::new(
                vec![LineAllocation { line, amount }],
                vec![DocumentAllocation {
                    document: doc,
                    amount: usd(doc_amount),
                }],
                vec![],
            )
            .unwrap(),
            score: ScoreBreakdown::new(true, true, true, 8, true).unwrap(),
            commit: true,
        },
    }
}

// --- Immutable versions ---------------------------------------------------------------------------

/// A rule version's content never changes once written; only its status may move
/// `proposed` → `approved`, exactly once, with a decision each time. Raw SQL gets the
/// same refusal (the database, not the API, is the guarantee).
#[tokio::test]
async fn a_rule_version_is_immutable_once_written() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "bank fees",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    rules::approve(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        1,
        user,
        true,
    )
    .await
    .unwrap();

    // Content is frozen: every column except status/approved_* refuses, even raw SQL.
    for sql in [
        "UPDATE recon.rule_versions SET predicate = '{}'::jsonb",
        "UPDATE recon.rule_versions SET action = 'assign_counterparty'",
        "UPDATE recon.rule_versions SET action_arg = 'other'",
        "UPDATE recon.rule_versions SET auto_apply = false",
        "UPDATE recon.rule_versions SET proposed_by = gen_random_uuid()",
        "DELETE FROM recon.rule_versions",
        "UPDATE recon.rule_versions SET status = 'proposed'",
        "UPDATE recon.rule_versions SET status = 'withdrawn'",
    ] {
        assert!(
            sqlx::query(sql).execute(&db.pool).await.is_err(),
            "{sql} must be refused (an immutable version)"
        );
    }
    // The rule's own row freezes name and client, and is never deleted.
    assert!(
        sqlx::query("UPDATE recon.rules SET name = 'other'")
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM recon.rules")
            .execute(&db.pool)
            .await
            .is_err()
    );

    // Its decisions carry who proposed and approved, and the version they act on.
    let decisions =
        recon_db::decisions::for_subject(&db.pool, account.firm, SubjectKind::Rule, rule.id)
            .await
            .unwrap();
    let states: Vec<&str> = decisions.iter().map(|d| d.to_state.as_str()).collect();
    assert_eq!(states, ["proposed", "approved"], "{decisions:?}");
    assert_eq!(evidence(&decisions[1])["version"].as_i64().unwrap(), 1);
    common::replay_ok(&db, account.firm).await;
    db.cleanup().await;
}

/// An approved auto-apply exclusion commits at the flip: the line lands `excluded`
/// with a rule decision naming the rule and the version that made it (D-015).
#[tokio::test]
async fn an_auto_apply_rule_excludes_at_the_flip() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "bank fees",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    rules::approve(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        1,
        user,
        true,
    )
    .await
    .unwrap();

    import(
        &db.pool,
        &account,
        &dated_rows(2026, 3, &[1, 2, 3], "BANK FEE"),
    )
    .await
    .unwrap()
    .complete();
    // Days outside the first file's span (a date overlap would be a revision).
    import(&db.pool, &account, &month_rows(10, 2))
        .await
        .unwrap()
        .complete();

    let excluded = lines_in(&db.pool, &account, "excluded").await;
    assert_eq!(excluded.len(), 3);
    assert_eq!(lines_in(&db.pool, &account, "unreviewed").await.len(), 2);
    for line in excluded {
        let decisions =
            recon_db::decisions::for_subject(&db.pool, account.firm, SubjectKind::Line, line)
                .await
                .unwrap();
        let last = decisions.last().unwrap();
        assert_eq!(last.to_state, "excluded");
        assert_eq!(last.actor_kind, "rule");
        assert_eq!(last.actor_ref, format!("rule:{}@v1", rule.id));
        assert_eq!(last.reason_code, "out_of_scope");
        assert_eq!(evidence(last)["version"].as_i64().unwrap(), 1);
    }
    common::replay_ok(&db, account.firm).await;
    db.cleanup().await;
}

/// A proposed (not yet approved) version never applies; an approved version without
/// the owner's auto-apply mark proposes only — re-evaluation names it, commits nothing.
#[tokio::test]
async fn a_rule_only_auto_applies_after_approval_and_the_owners_mark() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "bank fees",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    // Still proposed: nothing may apply it.
    import(
        &db.pool,
        &account,
        &dated_rows(2026, 3, &[1, 2], "BANK FEE"),
    )
    .await
    .unwrap()
    .complete();
    assert_eq!(lines_in(&db.pool, &account, "excluded").await.len(), 0);

    // Approved without the owner's auto-apply mark: still proposals only.
    rules::approve(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        1,
        user,
        false,
    )
    .await
    .unwrap();
    import(
        &db.pool,
        &account,
        &dated_rows(2026, 3, &[3, 4], "BANK FEE"),
    )
    .await
    .unwrap()
    .complete();
    assert_eq!(lines_in(&db.pool, &account, "excluded").await.len(), 0);

    let diff = periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap();
    assert_eq!(diff.proposals.len(), 4, "{diff:?}");
    assert!(
        diff.proposals
            .iter()
            .all(|p| p.rule == rule.id && p.version == 1)
    );
    // Nothing committed: every line is still undecided.
    assert_eq!(lines_in(&db.pool, &account, "unreviewed").await.len(), 4);
    common::replay_ok(&db, account.firm).await;
    db.cleanup().await;
}

// --- Period close, lock, reopen --------------------------------------------------------------------

/// Close refuses while any line is `unreviewed` or `proposed`, or any exception lacks
/// a reviewer's acknowledgement (D-006); a closed period records the decision digest
/// and the chain head and locks its lines — even raw SQL — until an owner reopens it
/// with a reason, which is itself a decision.
#[tokio::test]
async fn a_period_locks_until_an_owner_reopens_it() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    import(&db.pool, &account, &rows(0, 3))
        .await
        .unwrap()
        .complete();
    let mut undecided = lines_in(&db.pool, &account, "unreviewed").await;
    assert_eq!(undecided.len(), 3);

    // Undecided lines refuse the close.
    let refused = periods::close(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, periods::PeriodError::UndecidedLines(3)));

    // Decide two, leave one a typed exception (unacknowledged).
    for line in undecided.drain(..2).map(LineId::from_uuid) {
        review::exclude(
            &db.pool,
            account.firm,
            account.client,
            line,
            user.as_uuid(),
            1,
            ExcludeReason::NonBusiness,
            None,
        )
        .await
        .unwrap();
    }
    let exception_line = LineId::from_uuid(undecided.pop().unwrap());
    let job = start_job(&db, &account).await;
    matching::commit_chunk(
        &db.pool,
        &job,
        &[DecidedLine {
            seq: 1,
            line: exception_line,
            outcome: Decided::Exception {
                kind: ExceptionKind::NoCandidate,
                candidates: vec![],
            },
        }],
        LEASE,
        TX_TIMEOUT,
    )
    .await
    .unwrap();

    // The live exception is unacknowledged: still no close.
    let refused = periods::close(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, periods::PeriodError::Unacknowledged(1)));

    // A reviewer acknowledges it; the line stays an exception (its type is history).
    review::acknowledge(
        &db.pool,
        account.firm,
        account.client,
        exception_line,
        user.as_uuid(),
    )
    .await
    .unwrap();
    let period = periods::close(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap();
    assert_eq!(period.status, "closed");
    let digest = period.digest.expect("a closed period stores its digest");
    assert!(period.chain_seq.unwrap() > 0 && !period.chain_head.unwrap().is_empty());

    // Locked: a status change on a line in the closed month refuses — even raw SQL,
    // and so does a review decision on it.
    assert!(
        sqlx::query(
            "UPDATE recon.statement_lines SET status = 'unreviewed', row_version = row_version + 1
              WHERE status = 'excluded'"
        )
        .execute(&db.pool)
        .await
        .is_err(),
        "a closed period's lines are locked"
    );
    let excluded_line = LineId::from_uuid(lines_in(&db.pool, &account, "excluded").await[0]);
    let refused = review::exclude(
        &db.pool,
        account.firm,
        account.client,
        excluded_line,
        user.as_uuid(),
        2,
        ExcludeReason::OutOfScope,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, review::ReviewError::PeriodClosed));

    // Imports into the closed month refuse by name too.
    let Err(refused) = import(
        &db.pool,
        &account,
        &dated_rows(2026, 3, &[20, 21], "LATE FEE"),
    )
    .await
    else {
        panic!("an import into a closed period must refuse")
    };
    assert!(matches!(refused, recon_db::DbError::PeriodClosed));

    // Re-evaluation of the closed period refuses.
    let refused = periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, periods::PeriodError::Closed));

    // Reopen needs a reason; the digest of the close is untouched.
    let refused = periods::reopen(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
        "   ",
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, periods::PeriodError::ReasonRequired));
    let period = periods::reopen(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
        "the auditor asked for one more check",
    )
    .await
    .unwrap();
    assert_eq!(period.status, "reopened");
    assert_eq!(
        period.digest.as_deref(),
        Some(digest.as_slice()),
        "the stored digest of the close is history, kept"
    );

    // The reopen is a decision; the line lock is off again.
    let decisions =
        recon_db::decisions::for_subject(&db.pool, account.firm, SubjectKind::Period, period.id)
            .await
            .unwrap();
    let states: Vec<&str> = decisions.iter().map(|d| d.to_state.as_str()).collect();
    assert_eq!(states, ["closed", "reopened"], "{decisions:?}");
    assert!(
        evidence(&decisions[1])["reason"]
            .as_str()
            .unwrap()
            .contains("auditor")
    );
    import(&db.pool, &account, &dated_rows(2026, 3, &[20], "LATE FEE"))
        .await
        .unwrap()
        .complete();

    common::replay_ok(&db, account.firm).await;
    db.cleanup().await;
}

// --- Failure case 5: a rule change never rewrites past decisions ------------------------------------

/// The `END_GOAL` failure case: rule v1 excludes `BANK FEE` lines in a closed March and
/// an open April; v2 changes the predicate. Afterwards: March's stored digest is
/// byte-identical, April's committed match and v1 exclusions are unchanged, the closed
/// March refuses re-evaluation until the owner reopens it with a reason, and
/// re-evaluation anywhere yields proposals and zero commits.
#[tokio::test]
async fn a_rule_change_never_rewrites_past_decisions() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (v1_predicate, v1_action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "bank fees",
        &v1_predicate,
        &v1_action,
    )
    .await
    .unwrap();
    rules::approve(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        1,
        user,
        true,
    )
    .await
    .unwrap();

    // March: only v1-matching lines — all land excluded at the flip → the month closes.
    import(
        &db.pool,
        &account,
        &dated_rows(2026, 3, &[1, 2], "BANK FEE"),
    )
    .await
    .unwrap()
    .complete();
    // April: v1-matching lines plus one line a T1 commit matches to a bill.
    import(
        &db.pool,
        &account,
        &dated_rows(2026, 4, &[1, 2], "BANK FEE"),
    )
    .await
    .unwrap()
    .complete();
    // One April line the rule does not match: it stays unreviewed for the T1 commit,
    // and a date outside March's spans keeps this file from being a revision.
    import(&db.pool, &account, &dated_rows(2026, 4, &[10], "PAYMENT"))
        .await
        .unwrap()
        .complete();
    import_documents(
        &db.pool,
        &account,
        "purchase_bill,INV-A,2026-03-01,2026-03-31,-1.00,USD,Acme Ltd,\n",
    )
    .await
    .unwrap()
    .complete();

    let march_period = periods::close(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap();
    let closed_digest = march_period.digest.clone().unwrap();

    // The April T1 commit.
    let unreviewed = lines_in(&db.pool, &account, "unreviewed").await;
    assert_eq!(unreviewed.len(), 1, "{unreviewed:?}");
    let line = LineId::from_uuid(unreviewed[0]);
    let doc = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM recon.documents WHERE firm_id = $1 AND kind = 'purchase_bill'",
    )
    .bind(account.firm.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let doc_amount: i64 =
        sqlx::query_scalar("SELECT amount_minor FROM recon.documents WHERE id = $1")
            .bind(doc)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let job = start_job(&db, &account).await;
    matching::commit_chunk(
        &db.pool,
        &job,
        &[t1(line, DocumentId::from_uuid(doc), doc_amount)],
        LEASE,
        TX_TIMEOUT,
    )
    .await
    .unwrap();
    let matched_before =
        recon_db::decisions::for_subject(&db.pool, account.firm, SubjectKind::Line, line.as_uuid())
            .await
            .unwrap();
    assert_eq!(matched_before.last().unwrap().to_state, "matched");

    // v2: a different predicate, approved — v1's decisions are history.
    let (v2_predicate, v2_action) = (
        RulePredicate {
            narration: Some(TextMatch {
                op: TextOp::Contains,
                value: "late fee".to_owned(),
            }),
            ..RulePredicate::default()
        },
        RuleAction::Exclude {
            reason: "out_of_scope".to_owned(),
        },
    );
    rules::propose_version(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        user,
        &v2_predicate,
        &v2_action,
    )
    .await
    .unwrap();
    rules::approve(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        2,
        user,
        true,
    )
    .await
    .unwrap();

    // (a) the closed period's decision digest is byte-identical.
    let recomputed = periods::digest(&db.pool, account.firm, account.client, account.id, march())
        .await
        .unwrap();
    assert_eq!(recomputed.as_slice(), closed_digest.as_slice());
    // (b) committed matches and v1 exclusions in the open period are unchanged.
    let matched_after =
        recon_db::decisions::for_subject(&db.pool, account.firm, SubjectKind::Line, line.as_uuid())
            .await
            .unwrap();
    assert_eq!(
        matched_before.len(),
        matched_after.len(),
        "no new decision on the committed line"
    );
    assert_eq!(lines_in(&db.pool, &account, "matched").await.len(), 1);
    // (c) re-evaluation is proposals and zero commits — and the closed March refuses.
    let refused = periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, periods::PeriodError::Closed));
    let diff = periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        april(),
        user,
    )
    .await
    .unwrap();
    assert_eq!(diff.proposals.len(), 0, "April has no undecided lines");
    assert_eq!(lines_in(&db.pool, &account, "matched").await.len(), 1);
    // (d) the owner reopens with a reason; only then does March re-evaluate.
    periods::reopen(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
        "re-checking under rule v2",
    )
    .await
    .unwrap();
    let diff = periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap();
    assert_eq!(diff.proposals.len(), 0, "March's lines are all decided");
    // …and even after reopening, the stored digest of the close is byte-identical.
    let recomputed = periods::digest(&db.pool, account.firm, account.client, account.id, march())
        .await
        .unwrap();
    assert_eq!(recomputed.as_slice(), closed_digest.as_slice());

    common::replay_ok(&db, account.firm).await;
    db.cleanup().await;
}

/// Versions are numbered once each; only one version is active; re-approving a decided
/// version conflicts; a retired rule refuses new versions and never applies.
#[tokio::test]
async fn versions_are_numbered_and_a_retired_rule_stops_applying() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "bank fees",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    rules::approve(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        1,
        user,
        true,
    )
    .await
    .unwrap();
    // Approving the same version again is a conflict, not a second approval.
    assert!(matches!(
        rules::approve(
            &db.pool,
            account.firm,
            account.client,
            rule.id,
            1,
            user,
            true,
        )
        .await
        .unwrap_err(),
        rules::RuleError::Conflict(_)
    ));

    // Retire: the rule stops applying; new versions are refused.
    rules::retire(&db.pool, account.firm, account.client, rule.id, user)
        .await
        .unwrap();
    assert!(matches!(
        rules::propose_version(
            &db.pool,
            account.firm,
            account.client,
            rule.id,
            user,
            &predicate,
            &action,
        )
        .await
        .unwrap_err(),
        rules::RuleError::Retired
    ));
    import(&db.pool, &account, &dated_rows(2026, 3, &[5], "BANK FEE"))
        .await
        .unwrap()
        .complete();
    assert_eq!(lines_in(&db.pool, &account, "excluded").await.len(), 0);
    common::replay_ok(&db, account.firm).await;
    db.cleanup().await;
}

/// Rules and periods are tenant data: another firm cannot see or act on them, and a
/// rule never evaluates outside its own client.
#[tokio::test]
async fn rules_and_periods_keep_their_tenant() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let other = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "bank fees",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    // Acting on it through another tenant is NotFound, not a leak.
    assert!(matches!(
        rules::approve(&db.pool, other.firm, other.client, rule.id, 1, user, true,)
            .await
            .unwrap_err(),
        rules::RuleError::NotFound
    ));
    assert!(matches!(
        rules::retire(&db.pool, other.firm, other.client, rule.id, user)
            .await
            .unwrap_err(),
        rules::RuleError::NotFound
    ));
    assert!(
        rules::list(
            &db.pool,
            other.firm,
            other.client,
            rules::RuleListFilter::All,
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(matches!(
        periods::close(
            &db.pool,
            other.firm,
            other.client,
            account.id,
            march(),
            user,
        )
        .await
        .unwrap_err(),
        periods::PeriodError::NotFound
    ));
    common::replay_ok(&db, account.firm).await;
    db.cleanup().await;
}

/// S1-1 (failure case 1's race): a flip in flight holds the account's advisory
/// lock; a close racing it is refused busy — never commits a digest the
/// in-flight lines are absent from. Two real connections; a [`imports::FlipHook`]
/// holds the flip inside its transaction at [`imports::FlipPoint::LinesInserted`].
#[tokio::test]
async fn a_close_during_a_flip_is_refused_busy() {
    struct Gate {
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl imports::FlipHook for Gate {
        async fn reached(&self, point: imports::FlipPoint) {
            if matches!(point, imports::FlipPoint::LinesInserted) {
                self.reached.notify_one();
                self.release.notified().await;
            }
        }
    }
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let body = format!("{}{}", common::HEADER, dated_rows(2026, 3, &[1, 2], "FEE"));
    let (staging, summary) = common::staged(&db.pool, &account, body.as_bytes())
        .await
        .unwrap();
    let gate = std::sync::Arc::new(Gate {
        reached: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let flip = {
        let pool = db.pool.clone();
        let gate = std::sync::Arc::clone(&gate);
        tokio::spawn(async move {
            imports::flip(
                &pool,
                staging,
                &summary,
                common::OPERATOR,
                &*gate,
                common::FLIP_TIMEOUT,
            )
            .await
        })
    };
    gate.reached.notified().await;
    let refused = periods::close(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await;
    let Err(refused) = refused else {
        panic!("a close raced an in-flight flip and committed — the busy refusal is missing");
    };
    assert!(
        matches!(refused, periods::PeriodError::AccountBusy),
        "a close raced an in-flight flip and answered {refused:?} — it must refuse busy, \
         never commit a digest the new lines are absent from"
    );
    gate.release.notify_one();
    flip.await.unwrap().unwrap();
    assert_eq!(lines_in(&db.pool, &account, "unreviewed").await.len(), 2);
    db.cleanup().await;
}

/// S2-7: a rule's version history is bounded — the cap+1'th proposal refuses by
/// name and a listing never returns more than the cap.
#[tokio::test]
async fn a_rules_versions_are_capped() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "fees",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    // Version 1 exists from create; propose up to the cap.
    for _ in 1..rules::MAX_VERSIONS_PER_RULE {
        rules::propose_version(
            &db.pool,
            account.firm,
            account.client,
            rule.id,
            user,
            &predicate,
            &action,
        )
        .await
        .unwrap();
    }
    let refused = rules::propose_version(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        user,
        &predicate,
        &action,
    )
    .await;
    assert!(
        matches!(refused, Err(rules::RuleError::VersionCap)),
        "the cap+1'th proposal answered {refused:?} — the version history must be bounded"
    );
    let listed = rules::list(
        &db.pool,
        account.firm,
        account.client,
        rules::RuleListFilter::Active,
    )
    .await
    .unwrap();
    assert!(
        listed[0].versions.len()
            <= usize::try_from(rules::MAX_VERSIONS_PER_RULE).unwrap_or(usize::MAX)
    );
    db.cleanup().await;
}

/// S2-7: two creates racing the client's last rule slot land exactly once —
/// the limit check and the insert are one serialization, not a read-then-write.
#[tokio::test]
async fn concurrent_creates_cannot_pass_the_client_limit() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    for i in 0..(rules::MAX_RULES_PER_CLIENT - 1) {
        rules::create(
            &db.pool,
            account.firm,
            account.client,
            user,
            &format!("rule {i}"),
            &predicate,
            &action,
        )
        .await
        .unwrap();
    }
    let (a, b) = tokio::join!(
        rules::create(
            &db.pool,
            account.firm,
            account.client,
            user,
            "racer a",
            &predicate,
            &action,
        ),
        rules::create(
            &db.pool,
            account.firm,
            account.client,
            user,
            "racer b",
            &predicate,
            &action,
        )
    );
    assert!(
        a.is_ok() ^ b.is_ok(),
        "two racing creates answered {a:?} and {b:?} — exactly one may land",
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM recon.rules WHERE firm_id = $1 AND client_id = $2",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, rules::MAX_RULES_PER_CLIENT);
    db.cleanup().await;
}

/// The deterministic half of the limit-race fix: while the client's rule-create
/// advisory lock is held, a create refuses by name — the count check and the
/// insert share one serialization (S2-7). `7264` is `RULES_LOCK`.
#[tokio::test]
async fn a_create_refuses_while_the_clients_rule_lock_is_held() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended($1::text, 7264))",
    )
    .bind(account.client.as_uuid())
    .execute(&mut *tx)
    .await
    .unwrap();
    let (predicate, action) = fee_rule();
    let refused = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "blocked",
        &predicate,
        &action,
    )
    .await;
    assert!(
        matches!(refused, Err(rules::RuleError::Busy)),
        "a create under the held lock answered {refused:?} — it must refuse busy"
    );
    tx.rollback().await.unwrap();
    db.cleanup().await;
}

/// S2-6 (D-076): the period lock covers exception writes, not only line writes.
/// A close racing an in-flight acknowledgement waits on the period's key-share
/// lock, then sees the acknowledged truth — the pre-guard close would read the
/// stale count and refuse the month it should have closed (or commit a digest
/// the landed decision was absent from).
#[tokio::test]
async fn a_close_waits_on_an_in_flight_acknowledgement() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    import(&db.pool, &account, &rows(0, 1))
        .await
        .unwrap()
        .complete();
    let line = LineId::from_uuid(lines_in(&db.pool, &account, "unreviewed").await[0]);
    let job = start_job(&db, &account).await;
    matching::commit_chunk(
        &db.pool,
        &job,
        &[DecidedLine {
            seq: 1,
            line,
            outcome: Decided::Exception {
                kind: ExceptionKind::NoCandidate,
                candidates: vec![],
            },
        }],
        LEASE,
        TX_TIMEOUT,
    )
    .await
    .unwrap();

    // Connection A: the acknowledgement's whole write shape, uncommitted — the
    // exception stamp AND its decision (the earlier form of this test only
    // stamped the row, proving a period-latch wait but not that an in-flight
    // decision writer blocks the close). The chain-first order means the close
    // now waits on A's chain-head lock before it can even see the period row.
    let mut a = recon_db::decisions::DecisionTx::begin(&db.pool, account.firm, account.client)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE recon.line_exceptions
            SET acknowledged_by = $3, acknowledged_at = now()
          WHERE firm_id = $1 AND line_id = $2 AND acknowledged_at IS NULL",
    )
    .bind(account.firm.as_uuid())
    .bind(line.as_uuid())
    .bind(user.as_uuid())
    .execute(&mut *a)
    .await
    .unwrap();
    recon_db::decisions::insert(
        &mut a,
        account.firm,
        &recon_db::decisions::NewDecision {
            client: account.client,
            subject_kind: SubjectKind::Line,
            subject_id: line.as_uuid(),
            from_state: Some("exception"),
            to_state: "exception",
            actor_kind: ActorKind::Person,
            actor_ref: "test",
            reason_code: "exception_acknowledged",
            evidence: b"{}",
        },
    )
    .await
    .unwrap();

    // Connection B: the close — it must block on the in-flight stamp, not read
    // the pre-ack count and refuse (or commit past it).
    let close = tokio::spawn({
        let pool = db.pool.clone();
        async move {
            periods::close(
                &pool,
                account.firm,
                account.client,
                account.id,
                march(),
                user,
            )
            .await
        }
    });
    // Wait on the definite signal: B is blocked on the period row's lock.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE wait_event_type = 'Lock' AND datname = current_database()",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the close finished ({:?}) or never blocked — it did not wait on the \
             in-flight acknowledgement's period lock",
            close.await.unwrap().err()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    a.commit().await.unwrap();
    close.await.unwrap().unwrap();
    db.cleanup().await;
}

/// N1: the flip's automatic exclusions run under the same evaluation bound as
/// re-evaluation — a file whose lines × rules exceed it is refused by name,
/// never run unbounded on the flip's worker.
#[tokio::test]
async fn an_import_over_the_evaluation_budget_is_refused_by_name() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    for i in 0..20 {
        let rule = rules::create(
            &db.pool,
            account.firm,
            account.client,
            user,
            &format!("rule {i}"),
            &predicate,
            &action,
        )
        .await
        .unwrap();
        rules::approve(
            &db.pool,
            account.firm,
            account.client,
            rule.id,
            1,
            user,
            true,
        )
        .await
        .unwrap();
    }
    // 2,000 lines of ~4 KiB narrations ≈ 8 MiB searched × 20 rules > 128 MiB.
    let narration = "x".repeat(4 * 1024);
    let mut csv = String::new();
    for i in 0..2_000 {
        use std::fmt::Write as _;
        let _ = writeln!(
            csv,
            "2026-03-01,,-1.00,USD,{narration},REF-20260301-{i},Acme Ltd,"
        );
    }
    match import(&db.pool, &account, &csv).await {
        Err(recon_db::DbError::EvaluationTooLarge) => {}
        Err(err) => panic!("the over-budget import was refused as {err:?}"),
        Ok(outcome) => panic!("the over-budget import was accepted: {outcome:?}"),
    }
}

#[tokio::test]
async fn a_re_evaluation_does_not_stall_writes_to_the_month() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    // Non-literal regex rules make the evaluation phase seconds long while
    // staying under the searched-bytes budget: ~1 MiB of narrations × 4 rules.
    for i in 0..4 {
        let rule = rules::create(
            &db.pool,
            account.firm,
            account.client,
            user,
            &format!("rule {i}"),
            &RulePredicate {
                narration: Some(TextMatch {
                    op: TextOp::Regex,
                    value: format!("nomatch{i}|[a-z]+q?zz{i}"),
                }),
                ..RulePredicate::default()
            },
            &RuleAction::Exclude {
                reason: "probe".to_string(),
            },
        )
        .await
        .unwrap();
        rules::approve(
            &db.pool,
            account.firm,
            account.client,
            rule.id,
            1,
            user,
            true,
        )
        .await
        .unwrap();
    }
    let narration = "x".repeat(4 * 1024);
    let mut csv = String::new();
    for i in 0..250 {
        use std::fmt::Write as _;
        let _ = writeln!(
            csv,
            "2026-03-01,,-1.00,USD,{narration},REF-20260301-{i},Acme Ltd,"
        );
    }
    import(&db.pool, &account, &csv).await.unwrap().complete();

    // The evaluation's own cost, measured uncontended.
    let start = std::time::Instant::now();
    periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap();
    let evaluation = start.elapsed();
    assert!(
        evaluation > Duration::from_millis(400),
        "the evaluation must be observable: {evaluation:?}"
    );

    // An ordinary writer holds the period row for 1.2 s while a second
    // re-evaluation runs. If the row lock spans the evaluation (the old shape)
    // the call serializes hold + eval ≈ E + 1.2 s; if the lock is taken only to
    // write the decision, the eval overlaps the hold ≈ E.
    let mut hold = db.pool.begin().await.unwrap();
    sqlx::query(
        "SELECT id FROM recon.periods
          WHERE firm_id = $1 AND client_id = $2 AND account_id = $3 AND month = $4
          FOR UPDATE",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(account.id.as_uuid())
    .bind(march())
    .fetch_one(&mut *hold)
    .await
    .unwrap();
    let start = std::time::Instant::now();
    let running = tokio::spawn({
        let pool = db.pool.clone();
        async move {
            periods::re_evaluate(
                &pool,
                account.firm,
                account.client,
                account.id,
                march(),
                user,
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    hold.commit().await.unwrap();
    running.await.unwrap().unwrap();
    let elapsed = start.elapsed();
    // New shape: the eval overlaps the hold → elapsed ≈ max(E, hold). Old
    // shape: the lock spans the eval → elapsed ≈ E + hold. The bound
    // E + hold/2 separates them for any E > hold/2 and tolerates the jitter
    // a loaded test host adds to both runs.
    assert!(
        elapsed < evaluation + Duration::from_millis(600),
        "the re-evaluation stalled behind a writer for the whole evaluation: \
         {elapsed:?} vs solo {evaluation:?}"
    );
}

/// S2-C: a proof that cannot be true by accident. The write is a real
/// `statement_lines` UPDATE — a `row_version` bump, legal without a decision —
/// so 0012's `statement_lines_period_guard_status` runs the transition-table
/// `FOR KEY SHARE` on the period. While the period is held `FOR UPDATE` the
/// spawned write must be unfinished AND visible in a `Lock` wait — the
/// assertions name the lock state, not the elapsed clock, so they cannot pass
/// on a write that never waited.
#[tokio::test]
async fn a_period_write_waits_while_the_months_lock_is_held() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    import(&db.pool, &account, &dated_rows(2026, 3, &[1], "FEE"))
        .await
        .unwrap()
        .complete();
    let line = lines_in(&db.pool, &account, "unreviewed").await[0];

    let mut hold = db.pool.begin().await.unwrap();
    sqlx::query(
        "SELECT id FROM recon.periods
          WHERE firm_id = $1 AND client_id = $2 AND account_id = $3 AND month = $4
          FOR UPDATE",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(account.id.as_uuid())
    .bind(march())
    .fetch_one(&mut *hold)
    .await
    .unwrap();

    // The real write: only `status`/`row_version` are mutable, and a version
    // bump fires the AFTER UPDATE period guard like every production writer.
    let write = tokio::spawn({
        let pool = db.pool.clone();
        async move {
            sqlx::query(
                "UPDATE recon.statement_lines SET row_version = row_version + 1
                  WHERE firm_id = $1 AND id = $2",
            )
            .bind(account.firm.as_uuid())
            .bind(line)
            .execute(&pool)
            .await
        }
    });

    // The write must be unfinished while the lock is held — and the waiter
    // must be observable as a Lock wait, not just assumed from timing. This
    // test's database is private to it, so the only Lock waiter inside is the
    // spawned write.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let lock_wait_seen = loop {
        assert!(
            !write.is_finished(),
            "the statement_lines write finished without waiting on the held period"
        );
        let waiter: Option<(String, String)> = sqlx::query_as(
            "SELECT wait_event_type, wait_event FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_optional(&db.pool)
        .await
        .unwrap();
        if let Some(w) = waiter {
            break w;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the write never showed a Lock wait on the held period"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(lock_wait_seen.0, "Lock");

    hold.commit().await.unwrap();
    write.await.unwrap().unwrap();
}

/// One guarded write: refused while the month is closed, accepted once its own
/// trigger is dropped — the drop is the proof the guard is the refusing layer.
macro_rules! guard {
    ($admin:expr, $write:expr, $trigger:literal, $table:literal) => {{
        let err = $write.execute($admin).await.unwrap_err();
        assert!(
            format!("{err:?}").to_lowercase().contains("closed"),
            "the write was not refused by the closed-period guard: {err:?}"
        );
        sqlx::query(concat!("DROP TRIGGER ", $trigger, " ON ", $table))
            .execute($admin)
            .await
            .unwrap();
    }};
}

#[tokio::test]
async fn the_closed_period_guards_refuse_writes() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    import(&db.pool, &account, &dated_rows(2026, 3, &[1, 2], "FEE"))
        .await
        .unwrap()
        .complete();
    let lines = lines_in(&db.pool, &account, "unreviewed").await;
    let match_line = lines[0];
    let alloc_line = lines[1];

    // Rows the guards resolve through, built while the month is open.
    let admin = db.admin_pool().await;
    let match_id = insert_match(&db.pool, account.firm, account.client).await;
    sqlx::query(
        "INSERT INTO recon.match_lines (firm_id, client_id, match_id, line_id, amount_minor)
         VALUES ($1, $2, $3, $4, -100)",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(match_id)
    .bind(match_line)
    .execute(&db.pool)
    .await
    .unwrap();
    import_documents(
        &db.pool,
        &account,
        "receipt,R-1,2026-03-05,,1.00,USD,Acme Ltd,\n",
    )
    .await
    .unwrap()
    .complete();
    let doc: Uuid = sqlx::query_scalar(
        "SELECT id FROM recon.documents WHERE firm_id = $1 AND client_id = $2 LIMIT 1",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let match2 = insert_match(&db.pool, account.firm, account.client).await;

    // The writes must stay domain-valid to reach the period guard (an allocation
    // needs an unreviewed line), so the month is marked closed directly — a real
    // close would refuse on the still-unreviewed line.
    let mut tx = recon_db::decisions::DecisionTx::begin(&db.pool, account.firm, account.client)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE recon.periods
            SET status = 'closed', closed_by = $5, closed_at = now(),
                row_version = row_version + 1, chain_seq = 0,
                digest = decode(repeat('00', 32), 'hex'),
                chain_head = decode(repeat('00', 32), 'hex')
          WHERE firm_id = $1 AND client_id = $2 AND account_id = $3 AND month = $4",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(account.id.as_uuid())
    .bind(march())
    .bind(user.as_uuid())
    .execute(&mut *tx)
    .await
    .unwrap();
    let period_id: Uuid =
        sqlx::query_scalar("SELECT id FROM recon.periods WHERE firm_id = $1 AND client_id = $2 AND account_id = $3 AND month = $4")
            .bind(account.firm.as_uuid())
            .bind(account.client.as_uuid())
            .bind(account.id.as_uuid())
            .bind(march())
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    recon_db::decisions::insert(
        &mut tx,
        account.firm,
        &recon_db::decisions::NewDecision {
            client: account.client,
            subject_kind: SubjectKind::Period,
            subject_id: period_id,
            from_state: Some("open"),
            to_state: "closed",
            actor_kind: ActorKind::Person,
            actor_ref: "test",
            reason_code: "test",
            evidence: b"{}",
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // decision_log insert: a line-subject decision is a write on the period too.
    {
        let mut tx = recon_db::decisions::DecisionTx::begin(&db.pool, account.firm, account.client)
            .await
            .unwrap();
        let err = recon_db::decisions::insert(
            &mut tx,
            account.firm,
            &recon_db::decisions::NewDecision {
                client: account.client,
                subject_kind: SubjectKind::Line,
                subject_id: match_line,
                from_state: Some("matched"),
                to_state: "excluded",
                actor_kind: ActorKind::Person,
                actor_ref: "test",
                reason_code: "test",
                evidence: b"{}",
            },
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:?}").to_lowercase().contains("closed"),
            "the line decision was not refused by the closed-period guard: {err:?}"
        );
        tx.rollback().await.unwrap();
        sqlx::query("DROP TRIGGER decision_log_period_guard_insert ON recon.decision_log")
            .execute(&admin)
            .await
            .unwrap();
        let mut tx = recon_db::decisions::DecisionTx::begin(&db.pool, account.firm, account.client)
            .await
            .unwrap();
        recon_db::decisions::insert(
            &mut tx,
            account.firm,
            &recon_db::decisions::NewDecision {
                client: account.client,
                subject_kind: SubjectKind::Line,
                subject_id: match_line,
                from_state: Some("matched"),
                to_state: "excluded",
                actor_kind: ActorKind::Person,
                actor_ref: "test",
                reason_code: "test",
                evidence: b"{}",
            },
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
    }

    // match_lines insert: a new allocation into the closed month.
    guard!(
        &admin,
        sqlx::query(
            "INSERT INTO recon.match_lines (firm_id, client_id, match_id, line_id, amount_minor)
             VALUES ($1, $2, $3, $4, -100)",
        )
        .bind(account.firm.as_uuid())
        .bind(account.client.as_uuid())
        .bind(match2)
        .bind(alloc_line),
        "match_lines_period_guard_insert",
        "recon.match_lines"
    );
    // matches update: a status change resolves through its allocations — and
    // takes its own decision (RCM01/RCM02) to stay domain-valid.
    {
        let mut tx = recon_db::decisions::DecisionTx::begin(&admin, account.firm, account.client)
            .await
            .unwrap();
        let err = reject_match(&mut tx, account.firm, account.client, match_id)
            .await
            .unwrap_err();
        assert!(
            format!("{err:?}").to_lowercase().contains("closed"),
            "the match update was not refused by the closed-period guard: {err:?}"
        );
        tx.rollback().await.unwrap();
        sqlx::query("DROP TRIGGER matches_period_guard_update ON recon.matches")
            .execute(&admin)
            .await
            .unwrap();
        let mut tx = recon_db::decisions::DecisionTx::begin(&admin, account.firm, account.client)
            .await
            .unwrap();
        reject_match(&mut tx, account.firm, account.client, match_id)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
    }
    // match_documents insert.
    guard!(
        &admin,
        sqlx::query(
            "INSERT INTO recon.match_documents (firm_id, client_id, match_id, document_id, amount_minor)
             VALUES ($1, $2, $3, $4, 100)",
        )
        .bind(account.firm.as_uuid())
        .bind(account.client.as_uuid())
        .bind(match_id)
        .bind(doc),
        "match_documents_period_guard_insert",
        "recon.match_documents"
    );
    // match_residuals insert.
    guard!(
        &admin,
        sqlx::query(
            "INSERT INTO recon.match_residuals (firm_id, client_id, match_id, code, amount_minor)
             VALUES ($1, $2, $3, 'rounding', 1)",
        )
        .bind(account.firm.as_uuid())
        .bind(account.client.as_uuid())
        .bind(match_id),
        "match_residuals_period_guard_insert",
        "recon.match_residuals"
    );
    // proposals insert.
    guard!(
        &admin,
        sqlx::query(
            "INSERT INTO recon.proposals
                 (firm_id, client_id, line_id, match_id, actor, engine_version, candidates)
             VALUES ($1, $2, $3, $4, 'engine', 'test', $5)",
        )
        .bind(account.firm.as_uuid())
        .bind(account.client.as_uuid())
        .bind(alloc_line)
        .bind(match2)
        .bind(vec![doc]),
        "proposals_period_guard_insert",
        "recon.proposals"
    );
    // Every write the guard refused now lands — proving the trigger was the wall.
    sqlx::query(
        "INSERT INTO recon.match_lines (firm_id, client_id, match_id, line_id, amount_minor)
         VALUES ($1, $2, $3, $4, -100)",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(match2)
    .bind(alloc_line)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO recon.match_documents (firm_id, client_id, match_id, document_id, amount_minor)
         VALUES ($1, $2, $3, $4, 100)",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(match_id)
    .bind(doc)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO recon.match_residuals (firm_id, client_id, match_id, code, amount_minor)
         VALUES ($1, $2, $3, 'rounding', 1)",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(match_id)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO recon.proposals
             (firm_id, client_id, line_id, match_id, actor, engine_version, candidates)
         VALUES ($1, $2, $3, $4, 'engine', 'test', $5)",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(alloc_line)
    .bind(match2)
    .bind(vec![doc])
    .execute(&admin)
    .await
    .unwrap();
}

/// A domain-valid status change on a match — the update plus its decision.
async fn reject_match(
    tx: &mut recon_db::decisions::DecisionTx<'_>,
    firm: FirmId,
    client: ClientId,
    id: Uuid,
) -> Result<(), recon_db::DbError> {
    sqlx::query(
        "UPDATE recon.matches
            SET status = 'rejected', row_version = row_version + 1
          WHERE firm_id = $1 AND id = $2",
    )
    .bind(firm.as_uuid())
    .bind(id)
    .execute(&mut **tx)
    .await?;
    recon_db::decisions::insert(
        tx,
        firm,
        &recon_db::decisions::NewDecision {
            client,
            subject_kind: SubjectKind::Match,
            subject_id: id,
            from_state: Some("proposed"),
            to_state: "rejected",
            actor_kind: ActorKind::Person,
            actor_ref: "test",
            reason_code: "test",
            evidence: b"{}",
        },
    )
    .await?;
    Ok(())
}

/// N5 — the decision-chain lock precedes the period lock on every path that
/// writes decisions, so a writer holding `chain_heads` and reaching for the
/// period cannot deadlock with `re_evaluate` (which used to take them in the
/// opposite order → 40P01 → 503).
#[tokio::test]
async fn the_chain_lock_orders_before_the_period_so_no_deadlock() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    import(&db.pool, &account, &dated_rows(2026, 3, &[1], "FEE"))
        .await
        .unwrap()
        .complete();
    let line = lines_in(&db.pool, &account, "unreviewed").await[0];
    let user = owner(&db.pool, account.firm, "owner").await;

    // Writer order (the chain trigger's): chain_heads FOR UPDATE, then the
    // period via periods_lock_lines' FOR KEY SHARE.
    let mut w = db.pool.begin().await.unwrap();
    sqlx::query("SELECT recon.chain_heads_lock($1, $2)")
        .bind(account.firm.as_uuid())
        .bind(account.client.as_uuid())
        .execute(&mut *w)
        .await
        .unwrap();
    let eval = tokio::spawn({
        let pool = db.pool.clone();
        async move {
            periods::re_evaluate(
                &pool,
                account.firm,
                account.client,
                account.id,
                march(),
                user,
            )
            .await
        }
    });
    // No sleeps: re_evaluate must appear in pg_locks waiting on the chain row,
    // holding nothing else — the proof it took the chain lock before its first
    // period lock. (The old form slept 50/300 ms and proved neither order.)
    assert_waiters_hold_only_the_chain(&db.pool).await;
    // Now reach for the period the way a writer does, while re_evaluate is
    // parked on the chain. With the old order it would hold the period FOR
    // UPDATE and wait on chain_heads — the deadlock detector kills one of them.
    let reached = sqlx::query("SELECT recon.periods_lock_lines($1, $2::uuid[])")
        .bind(account.firm.as_uuid())
        .bind(vec![line])
        .execute(&mut *w)
        .await;
    assert!(reached.is_ok(), "the writer deadlocked: {reached:?}");
    w.commit().await.unwrap();
    eval.await.unwrap().expect("re_evaluate deadlocked");
}

/// N7 — retired rules hold no capacity: a client at the active cap is refused
/// `rule_limit`, but retiring a rule frees the slot.
#[tokio::test]
async fn a_retired_rule_frees_its_cap_slot() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    for i in 0..recon_db::rules::MAX_RULES_PER_CLIENT {
        sqlx::query("INSERT INTO recon.rules (firm_id, id, client_id, name, status) VALUES ($1, $2, $3, $4, 'active')")
            .bind(account.firm.as_uuid())
            .bind(Uuid::now_v7())
            .bind(account.client.as_uuid())
            .bind(format!("r{i}"))
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let (predicate, action) = fee_rule();
    let refused = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "cap",
        &predicate,
        &action,
    )
    .await;
    assert!(
        matches!(refused, Err(rules::RuleError::Limit)),
        "{refused:?}"
    );
    let r0: Uuid = sqlx::query_scalar(
        "SELECT id FROM recon.rules WHERE firm_id=$1 AND client_id=$2 AND name='r0'",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    rules::retire(&db.pool, account.firm, account.client, r0, user)
        .await
        .unwrap();
    rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "cap",
        &predicate,
        &action,
    )
    .await
    .expect("a retired rule must free its cap slot");
}

/// N6 — the trigger hot path measured: an all-excluded import runs two
/// statement-level trigger passes per line-write statement; the flip's total
/// is compared with a no-rule import of the same size, plus a direct
/// `periods_lock_lines` call over the import's ids. Run with --ignored
/// --nocapture; numbers are recorded under perf/results/.
#[tokio::test]
#[ignore = "measurement; run by hand, recorded under perf/results"]
async fn n6_measure_the_exclusion_trigger_cost() {
    let db = TestDb::new().await;
    let days: Vec<u32> = (1..=28).collect();
    // Same file twice: once with an auto-apply exclude rule, once without.
    let mut body = String::new();
    for round in 0..40 {
        for d in &days {
            use std::fmt::Write as _;
            let _ = writeln!(
                body,
                "2026-03-{d:02},,-1.{:02},USD,BANK FEE CHARGE {d},{d}{round}X,BANK,",
                round % 100
            );
        }
    }
    let ruled = tenant(&db.pool).await;
    let user = owner(&db.pool, ruled.firm, "owner").await;
    let (p, a) = fee_rule();
    let rule = rules::create(&db.pool, ruled.firm, ruled.client, user, "fee", &p, &a)
        .await
        .unwrap();
    rules::approve(&db.pool, ruled.firm, ruled.client, rule.id, 1, user, true)
        .await
        .unwrap();
    let start = std::time::Instant::now();
    let imported = import(&db.pool, &ruled, &body).await.unwrap().complete();
    let with_rule = start.elapsed();
    let ids = lines_in(&db.pool, &ruled, "excluded").await;
    assert_eq!(ids.len(), 1120, "{imported:?}");

    let plain = tenant(&db.pool).await;
    let start = std::time::Instant::now();
    import(&db.pool, &plain, &body).await.unwrap().complete();
    let without_rule = start.elapsed();

    let start = std::time::Instant::now();
    sqlx::query("SELECT recon.periods_lock_lines($1, $2::uuid[])")
        .bind(ruled.firm.as_uuid())
        .bind(ids.clone())
        .execute(&db.pool)
        .await
        .unwrap();
    let lock_scan = start.elapsed();
    eprintln!(
        "N6 measurement: rows=1120 flip_with_auto_exclude={with_rule:?} \
         flip_no_rule={without_rule:?} periods_lock_lines_1120_ids={lock_scan:?}"
    );
}

// ---------------------------------------------------------------------------
// S2-A — the chain-head lock precedes every period-family lock, per writer.
// Each test holds (firm, client)'s chain head, runs the REAL writer, and
// observes it in pg_locks: a waiter on `chain_heads` holding no row lock on
// any other relation — the shape that cannot deadlock with a waiting close,
// which queues behind it on the same lock. No sleeps anywhere: the lock
// itself is the signal.
// ---------------------------------------------------------------------------

/// Holds (firm, client)'s chain head until the caller commits.
async fn chain_held(
    pool: &PgPool,
    firm: FirmId,
    client: ClientId,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT recon.chain_heads_lock($1, $2)")
        .bind(firm.as_uuid())
        .bind(client.as_uuid())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Polls `pg_locks` until a backend is parked inside `chain_heads_lock`, then
/// asserts every such waiter holds no row lock on any other relation — its
/// first lock was the chain's. A `FOR UPDATE` wait shows in `pg_locks` as the
/// waiter's granted `tuple` pin on `chain_heads` plus an ungranted
/// `transactionid` share on the holder's xid (there is no ungranted tuple row:
/// that is the speculative-lock machinery, verified against `pg_locks` directly).
async fn assert_waiters_hold_only_the_chain(pool: &PgPool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiters: Vec<i32> = sqlx::query_scalar(
            "SELECT l.pid FROM pg_locks l
                JOIN pg_class c ON l.relation = c.oid
                JOIN pg_namespace n ON c.relnamespace = n.oid
              WHERE n.nspname = 'recon' AND c.relname = 'chain_heads'
                AND l.locktype = 'tuple' AND l.granted
                AND EXISTS (
                    SELECT 1 FROM pg_locks w
                     WHERE w.pid = l.pid AND w.locktype = 'transactionid'
                       AND NOT w.granted
                )",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        if !waiters.is_empty() {
            for pid in &waiters {
                let held: Vec<String> = sqlx::query_scalar(
                    "SELECT c.relname FROM pg_locks l
                        JOIN pg_class c ON l.relation = c.oid
                        JOIN pg_namespace n ON c.relnamespace = n.oid
                      WHERE l.pid = $1 AND l.locktype = 'tuple' AND l.granted
                        AND NOT (n.nspname = 'recon' AND c.relname = 'chain_heads')",
                )
                .bind(*pid)
                .fetch_all(pool)
                .await
                .unwrap();
                assert!(
                    held.is_empty(),
                    "pid {pid} waits on chain_heads while holding row locks on \
                     {held:?} — it took a period-family lock before the chain"
                );
            }
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no writer ever waited on chain_heads — it is not locking the chain first"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Asserts a subject row is NOT locked: `FOR UPDATE NOWAIT` must succeed. A
/// writer parked on the chain that had first grabbed this row would force the
/// probe to answer `55P03` — row locks are invisible in `pg_locks` for their
/// holder (they live in the tuple's `xmax`), so the lock itself is probed.
async fn probe_row_unlocked(pool: &PgPool, rel: &str, firm: Uuid, id: Uuid) {
    let mut tx = pool.begin().await.unwrap();
    let probed = sqlx::query(sqlx::AssertSqlSafe(format!(
        // `rel` is a literal inside this file — the subjects the writers lock.
        "SELECT 1 FROM recon.{rel} WHERE firm_id = $1 AND id = $2 FOR UPDATE NOWAIT"
    )))
    .bind(firm)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await;
    match probed {
        Ok(_) => {}
        Err(e) => {
            let locked = e
                .as_database_error()
                .and_then(|d| d.code().map(std::borrow::Cow::into_owned))
                .is_some_and(|code| code == "55P03");
            assert!(
                !locked,
                "the writer holds the {rel} row's lock while parked on                  chain_heads — it took a period-family lock before the chain"
            );
            panic!("the NOWAIT probe failed another way: {e:?}");
        }
    }
    tx.rollback().await.unwrap();
}

/// A close that will queue behind the held chain — the half of the deadlock
/// pair the writer must not itself be able to be deadlocked by.
fn waiting_close(
    pool: &PgPool,
    account: &Account,
    user: UserId,
) -> tokio::task::JoinHandle<Result<periods::Period, periods::PeriodError>> {
    let (pool, firm, client, account_id, month) = (
        pool.clone(),
        account.firm,
        account.client,
        account.id,
        march(),
    );
    tokio::spawn(async move { periods::close(&pool, firm, client, account_id, month, user).await })
}

/// A `re_evaluate` queued on the same chain — for writers that contend for the
/// account latch themselves (a close would answer them `AccountBusy`, which is
/// the latch working, not the lock order under test).
fn waiting_eval(
    pool: &PgPool,
    account: &Account,
    user: UserId,
) -> tokio::task::JoinHandle<Result<periods::ReEvaluation, periods::PeriodError>> {
    let (pool, firm, client, account_id, month) = (
        pool.clone(),
        account.firm,
        account.client,
        account.id,
        march(),
    );
    tokio::spawn(
        async move { periods::re_evaluate(&pool, firm, client, account_id, month, user).await },
    )
}

/// The fixture every line/exception writer needs: one imported, unreviewed line.
async fn unreviewed_line(db: &TestDb, account: &Account) -> LineId {
    import(&db.pool, account, &dated_rows(2026, 3, &[1], "FEE"))
        .await
        .unwrap()
        .complete();
    LineId::from_uuid(lines_in(&db.pool, account, "unreviewed").await[0])
}

/// One line parked as a typed exception (the acknowledge/close fixture).
async fn exception_line(db: &TestDb, account: &Account) -> LineId {
    let line = unreviewed_line(db, account).await;
    let job = start_job(db, account).await;
    matching::commit_chunk(
        &db.pool,
        &job,
        &[DecidedLine {
            seq: 1,
            line,
            outcome: Decided::Exception {
                kind: ExceptionKind::NoCandidate,
                candidates: vec![],
            },
        }],
        LEASE,
        TX_TIMEOUT,
    )
    .await
    .unwrap();
    line
}

/// The client's period row for March, when one exists.
async fn period_id(pool: &PgPool, account: &Account) -> Option<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM recon.periods
          WHERE firm_id = $1 AND client_id = $2 AND account_id = $3 AND month = $4",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(account.id.as_uuid())
    .bind(march())
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// A held revision: the second file is the bank's re-export — a changed amount,
/// a dropped row and a new one (the shape revisions.rs proves against).
async fn held_revision(db: &TestDb, account: &Account) -> ImportId {
    import(&db.pool, account, &month_rows(0, 20))
        .await
        .unwrap()
        .complete();
    let mut lines: Vec<String> = month_rows(0, 20).lines().map(str::to_owned).collect();
    lines[4] = lines[4].replace("-5.04", "-5.40");
    lines.insert(
        10,
        "2026-03-10,,-99.99,USD,LATE POSTING,REF-NEW,Acme Ltd,".to_owned(),
    );
    lines.remove(7);
    let mut body = String::new();
    for r in lines {
        writeln!(body, "{r}").unwrap();
    }
    let held = import(&db.pool, account, &body).await.unwrap().revision();
    ImportId::from_uuid(held.id)
}

#[tokio::test]
async fn the_flip_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let bytes = format!("{}{}", common::HEADER, month_rows(0, 3));
    let (staging, summary) = common::staged(&db.pool, &account, bytes.as_bytes())
        .await
        .unwrap();
    let import_id = staging.id.as_uuid();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let pool = db.pool.clone();
        async move {
            imports::flip(
                &pool,
                staging,
                &summary,
                common::OPERATOR,
                &imports::NoHook,
                common::FLIP_TIMEOUT,
            )
            .await
        }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "imports", account.firm.as_uuid(), import_id).await;
    let eval = waiting_eval(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = eval.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_refuse_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let bytes = format!("{}{}", common::HEADER, month_rows(0, 3));
    let (staging, summary) = common::staged(&db.pool, &account, bytes.as_bytes())
        .await
        .unwrap();
    let import_id = staging.id.as_uuid();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let pool = db.pool.clone();
        async move {
            let refusal = imports::Refusal {
                code: "rows_refused",
                rows_read: Some(summary.rows_read),
                rows_refused: summary.rows_refused,
                refusals: &summary.refusals,
                file_hash: Some(summary.file_hash),
                file_bytes: summary.file_bytes,
                question: None,
            };
            imports::refuse(&pool, staging, &refusal, common::OPERATOR).await
        }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "imports", account.firm.as_uuid(), import_id).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_discard_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let staging = imports::begin(&db.pool, &account, LEASE).await.unwrap();
    let import_id = staging.id.as_uuid();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let pool = db.pool.clone();
        async move { imports::discard(&pool, staging, common::OPERATOR).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "imports", account.firm.as_uuid(), import_id).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    assert!(writer.await.unwrap().unwrap());
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_sweep_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let staging = imports::begin(&db.pool, &account, LEASE).await.unwrap();
    sqlx::query(
        "UPDATE recon.imports SET lease_until = pg_catalog.clock_timestamp() - interval '1 second'
          WHERE firm_id = $1 AND id = $2",
    )
    .bind(account.firm.as_uuid())
    .bind(staging.id.as_uuid())
    .execute(&db.pool)
    .await
    .unwrap();
    let import_id = staging.id.as_uuid();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let pool = db.pool.clone();
        async move { imports::sweep(&pool, 100, 100_000).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "imports", account.firm.as_uuid(), import_id).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    let report = writer.await.unwrap().unwrap();
    assert_eq!(report.discarded, 1);
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_accept_revision_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let id = held_revision(&db, &account).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm) = (db.pool.clone(), account.firm);
        async move {
            imports::accept_revision(&pool, firm, id, common::OPERATOR, common::FLIP_TIMEOUT).await
        }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "imports", account.firm.as_uuid(), id.as_uuid()).await;
    let eval = waiting_eval(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = eval.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_reject_revision_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let id = held_revision(&db, &account).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm) = (db.pool.clone(), account.firm);
        async move { imports::reject_revision(&pool, firm, id, common::OPERATOR).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "imports", account.firm.as_uuid(), id.as_uuid()).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_commit_chunk_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let line = unreviewed_line(&db, &account).await;
    let job = start_job(&db, &account).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let pool = db.pool.clone();
        async move {
            matching::commit_chunk(
                &pool,
                &job,
                &[DecidedLine {
                    seq: 1,
                    line,
                    outcome: Decided::Exception {
                        kind: ExceptionKind::NoCandidate,
                        candidates: vec![],
                    },
                }],
                LEASE,
                TX_TIMEOUT,
            )
            .await
        }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(
        &db.pool,
        "statement_lines",
        account.firm.as_uuid(),
        line.as_uuid(),
    )
    .await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_acknowledge_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let line = exception_line(&db, &account).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { review::acknowledge(&pool, firm, client, line, user.as_uuid()).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(
        &db.pool,
        "statement_lines",
        account.firm.as_uuid(),
        line.as_uuid(),
    )
    .await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_exclude_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let line = unreviewed_line(&db, &account).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move {
            review::exclude(
                &pool,
                firm,
                client,
                line,
                user.as_uuid(),
                1,
                ExcludeReason::NonBusiness,
                None,
            )
            .await
        }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(
        &db.pool,
        "statement_lines",
        account.firm.as_uuid(),
        line.as_uuid(),
    )
    .await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_approve_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    import(&db.pool, &account, &month_rows(0, 2))
        .await
        .unwrap()
        .complete();
    let id = insert_match(&db.pool, account.firm, account.client).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { review::approve(&pool, firm, client, id, user.as_uuid(), 1, false).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "matches", account.firm.as_uuid(), id).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_reject_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    import(&db.pool, &account, &month_rows(0, 2))
        .await
        .unwrap()
        .complete();
    let id = insert_match(&db.pool, account.firm, account.client).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { review::reject(&pool, firm, client, id, user.as_uuid(), 1).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "matches", account.firm.as_uuid(), id).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_manual_match_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let line = unreviewed_line(&db, &account).await;
    import_documents(
        &db.pool,
        &account,
        "purchase_bill,INV-1,2026-03-01,2026-03-31,-1.00,USD,Acme Ltd,\n",
    )
    .await
    .unwrap()
    .complete();
    let doc: Uuid = sqlx::query_scalar(
        "SELECT id FROM recon.documents WHERE firm_id = $1 AND client_id = $2 LIMIT 1",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { review::manual_match(&pool, firm, client, line, user.as_uuid(), &[doc], &[]).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(
        &db.pool,
        "statement_lines",
        account.firm.as_uuid(),
        line.as_uuid(),
    )
    .await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    // The match's own amounts are the engine's business; the lock order is the
    // claim here — a completed call (Ok or domain-refusal) means no deadlock.
    let _ = writer.await.unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_rule_create_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { rules::create(&pool, firm, client, user, "locked", &predicate, &action).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_rule_approve_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "to approve",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { rules::approve(&pool, firm, client, rule.id, 1, user, true).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "rules", account.firm.as_uuid(), rule.id).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_rule_retire_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "to retire",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { rules::retire(&pool, firm, client, rule.id, user).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(&db.pool, "rules", account.firm.as_uuid(), rule.id).await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_close_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let line = exception_line(&db, &account).await;
    review::acknowledge(&db.pool, account.firm, account.client, line, user.as_uuid())
        .await
        .unwrap();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { periods::close(&pool, firm, client, account.id, march(), user).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    if let Some(pid) = period_id(&db.pool, &account).await {
        probe_row_unlocked(&db.pool, "periods", account.firm.as_uuid(), pid).await;
    }
    // And a re_evaluate queues behind it on the same lock — no deadlock either way.
    let eval = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { periods::re_evaluate(&pool, firm, client, account.id, march(), user).await }
    });
    held.commit().await.unwrap();
    let period = writer.await.unwrap().unwrap();
    assert_eq!(period.status, "closed");
    let _ = eval.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_re_evaluate_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let line = unreviewed_line(&db, &account).await;
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { periods::re_evaluate(&pool, firm, client, account.id, march(), user).await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    probe_row_unlocked(
        &db.pool,
        "statement_lines",
        account.firm.as_uuid(),
        line.as_uuid(),
    )
    .await;
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn the_reopen_writer_locks_the_chain_before_its_first_write() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let line = exception_line(&db, &account).await;
    review::acknowledge(&db.pool, account.firm, account.client, line, user.as_uuid())
        .await
        .unwrap();
    periods::close(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await
    .unwrap();
    let held = chain_held(&db.pool, account.firm, account.client).await;
    let writer = tokio::spawn({
        let (pool, firm, client) = (db.pool.clone(), account.firm, account.client);
        async move { periods::reopen(&pool, firm, client, account.id, march(), user, "re-open").await }
    });
    assert_waiters_hold_only_the_chain(&db.pool).await;
    if let Some(pid) = period_id(&db.pool, &account).await {
        probe_row_unlocked(&db.pool, "periods", account.firm.as_uuid(), pid).await;
    }
    let close = waiting_close(&db.pool, &account, user);
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    let _ = close.await.unwrap();
    db.cleanup().await;
}

// --- S2-B: the permit and the deadline bound the CPU ---------------------------------------------------

/// A firm's second re-evaluation while one is in flight is refused by name —
/// the permit is one per firm so a tenant cannot wedge the blocking pool.
#[tokio::test]
async fn a_second_re_evaluation_is_refused_busy() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    import(&db.pool, &account, &month_rows(0, 3))
        .await
        .unwrap()
        .complete();

    let _permit = recon_db::testing::re_evaluation_permit(account.firm).unwrap();
    let refused = periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await;
    assert!(
        matches!(refused, Err(periods::PeriodError::ReEvaluationBusy)),
        "a second re-evaluation must be refused busy, got {refused:?}"
    );
    db.cleanup().await;
}

/// The permit outlives the deadline — held by the worker, not the caller's
/// frame. Park the worker on the gate, let the caller's bound lapse, then a
/// new re-evaluation is STILL busy; releasing the gate lets the worker see the
/// expired deadline and free the permit. Under the old shape (the permit in
/// the caller's `_permit`), the second call proceeds the moment the timeout
/// fires — the orphan keeps burning while the next evaluation starts.
#[tokio::test]
async fn a_timed_out_evaluation_keeps_its_permit_until_the_worker_ends() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    import(&db.pool, &account, &month_rows(0, 3))
        .await
        .unwrap()
        .complete();

    let gate = recon_db::testing::EvalGate::install(account.firm, account.client);
    let (pool, firm, client, account_id) =
        (db.pool.clone(), account.firm, account.client, account.id);
    let first = tokio::spawn(async move {
        periods::re_evaluate_within(
            &pool,
            firm,
            client,
            account_id,
            march(),
            user,
            Duration::from_millis(200),
        )
        .await
    });
    // Deterministic: the worker parked itself inside the closure — the permit
    // is provably in its hands, not the caller's. The barrier waits on a
    // blocking thread: this test's runtime is current-thread, so waiting here
    // would starve the spawned task before it ever reached the gate.
    let waiter = gate.clone();
    tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(move || waiter.wait_arrived()),
    )
    .await
    .expect("the evaluation worker never reached the gate")
    .unwrap();
    let refused = first.await.unwrap();
    assert!(
        matches!(refused, Err(periods::PeriodError::EvaluationTooLarge)),
        "the parked evaluation must lapse by deadline, got {refused:?}"
    );

    // The caller's timeout fired — but the worker still holds the permit.
    let second = periods::re_evaluate(
        &db.pool,
        account.firm,
        account.client,
        account.id,
        march(),
        user,
    )
    .await;
    assert!(
        matches!(second, Err(periods::PeriodError::ReEvaluationBusy)),
        "while the worker still runs the slot stays taken, got {second:?}"
    );

    // Release: the worker's own deadline check fires and the permit frees.
    gate.release().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if recon_db::testing::re_evaluation_permit(account.firm).is_ok() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the released worker never freed the firm's permit"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    db.cleanup().await;
}

/// The deadline is enforced inside the worker, not only by the caller's
/// timeout: a worker started with an already-expired deadline stops on its
/// first line check instead of scanning to the end.
#[tokio::test]
async fn an_evaluation_past_its_deadline_stops_instead_of_scanning() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    import(&db.pool, &account, &month_rows(0, 3))
        .await
        .unwrap()
        .complete();
    let lines = sqlx::query(
        "SELECT id, narration_norm, counterparty_norm, amount_minor, account_id
           FROM recon.statement_lines WHERE firm_id = $1 ORDER BY row_no",
    )
    .bind(account.firm.as_uuid())
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(lines.len(), 3);

    let (predicate, action) = fee_rule();
    let compiled = recon_domain::rule::CompiledPredicate::compile(&predicate, &action).unwrap();
    let permit = std::sync::Arc::new(tokio::sync::Semaphore::new(1))
        .try_acquire_owned()
        .unwrap();
    let timed_out = periods::run_evaluation_for_test(
        account.firm,
        account.client,
        vec![(Uuid::now_v7(), 1, compiled, action)],
        &lines,
        std::time::Instant::now(),
        permit,
    )
    .await
    .unwrap();
    assert!(timed_out, "the worker itself must stop at the deadline");
    db.cleanup().await;
}

/// The budget counts NFA states, not rules (S2-B): one regex whose NFA carries
/// S states costs S× every searched byte — under the old bytes × rule-count
/// bound this evaluation is admitted, under the states bound it refuses by name.
#[tokio::test]
async fn an_evaluation_budget_counts_nfa_states_not_rules() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;

    let predicate = RulePredicate {
        narration: Some(TextMatch {
            op: TextOp::Regex,
            value: "(a|b)*(abb|bab|aba){8}".to_owned(),
        }),
        ..RulePredicate::default()
    };
    let action = RuleAction::Exclude {
        reason: "out_of_scope".to_owned(),
    };
    let compiled = recon_domain::rule::CompiledPredicate::compile(&predicate, &action).unwrap();
    let states = compiled.work_states();
    assert!(
        states >= 2,
        "a regex must carry real NFA states, got {states}"
    );

    // One fabricated row whose narration is just past the states budget but
    // inside the old count budget: bytes × states > cap ≥ bytes × 1 rule.
    let bytes = (recon_domain::rule::MAX_EVALUATION_WORK_BYTES / states as u64) + 1;
    assert!(bytes <= recon_domain::rule::MAX_EVALUATION_WORK_BYTES);
    let lines = sqlx::query(
        "SELECT gen_random_uuid() AS id, repeat('x', $1::int) AS narration_norm,
                NULL::text AS counterparty_norm, -100::bigint AS amount_minor,
                $2::uuid AS account_id",
    )
    .bind(i64::try_from(bytes).unwrap())
    .bind(account.id.as_uuid())
    .fetch_all(&db.pool)
    .await
    .unwrap();

    let permit = std::sync::Arc::new(tokio::sync::Semaphore::new(1))
        .try_acquire_owned()
        .unwrap();
    let refused = periods::run_evaluation_for_test(
        account.firm,
        account.client,
        vec![(Uuid::now_v7(), 1, compiled, action)],
        &lines,
        std::time::Instant::now() + Duration::from_secs(60),
        permit,
    )
    .await;
    assert!(
        matches!(refused, Err(periods::PeriodError::EvaluationTooLarge)),
        "bytes × NFA states over the cap must refuse by name, got {refused:?}"
    );
    db.cleanup().await;
}

/// The flip's exclusion pass has the same in-worker deadline: with the bound
/// already lapsed the search refuses `EvaluationTooLarge` instead of scanning
/// the import's lines inside the account-locked transaction.
#[tokio::test]
async fn an_exclusion_search_past_its_deadline_is_refused() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let imported = import(&db.pool, &account, &month_rows(0, 3))
        .await
        .unwrap()
        .complete();
    let (predicate, action) = fee_rule();
    let rule = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "bank fees",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    rules::approve(
        &db.pool,
        account.firm,
        account.client,
        rule.id,
        1,
        user,
        true,
    )
    .await
    .unwrap();

    let mut tx = recon_db::decisions::DecisionTx::begin(&db.pool, account.firm, account.client)
        .await
        .unwrap();
    let refused = rules::apply_exclusions_within(
        &mut tx,
        account.firm,
        account.client,
        imported.id,
        Duration::ZERO,
    )
    .await;
    assert!(
        matches!(refused, Err(recon_db::DbError::EvaluationTooLarge)),
        "a lapsed exclusion deadline must refuse by name, got {refused:?}"
    );
    tx.rollback().await.unwrap();
    db.cleanup().await;
}

/// S2-E: create → retire cannot grow the rule table unboundedly. The create
/// cap counts live rules so retiring frees a slot (N7) — but a separate
/// ceiling counts every row the client ever made, or a `ManageRules` user loops
/// create → retire until any viewer's GET loads the whole table. The thousand
/// retired rules are seeded directly; only the refusing create exercises the
/// code under test.
#[tokio::test]
async fn retired_rules_still_count_toward_the_total_ceiling() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    sqlx::query(
        "INSERT INTO recon.rules (firm_id, id, client_id, name, status)
         SELECT $1, gen_random_uuid(), $2, 'retired ' || g, 'retired'
           FROM generate_series(1, $3) g",
    )
    .bind(account.firm.as_uuid())
    .bind(account.client.as_uuid())
    .bind(rules::MAX_TOTAL_RULES_PER_CLIENT)
    .execute(&db.pool)
    .await
    .unwrap();
    let (predicate, action) = fee_rule();
    let refused = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "one past the total ceiling",
        &predicate,
        &action,
    )
    .await;
    assert!(
        matches!(refused, Err(rules::RuleError::Limit)),
        "create past the total ceiling answered {refused:?} — retired rows must still count"
    );
    db.cleanup().await;
}

/// S2-E: the listing defaults to live rules — retired rules are history and
/// load only on request, and one windowed query serves every rule's versions
/// (no per-rule round-trip).
#[tokio::test]
async fn the_rule_list_defaults_to_live_rules() {
    let db = TestDb::new().await;
    let account = tenant(&db.pool).await;
    let user = owner(&db.pool, account.firm, "owner").await;
    let (predicate, action) = fee_rule();
    let kept = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "kept",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    let gone = rules::create(
        &db.pool,
        account.firm,
        account.client,
        user,
        "gone",
        &predicate,
        &action,
    )
    .await
    .unwrap();
    rules::retire(&db.pool, account.firm, account.client, gone.id, user)
        .await
        .unwrap();

    let active = rules::list(
        &db.pool,
        account.firm,
        account.client,
        rules::RuleListFilter::Active,
    )
    .await
    .unwrap();
    assert_eq!(
        active.len(),
        1,
        "the default listing must not load retired rules: {active:?}"
    );
    assert_eq!(active[0].id, kept.id);
    assert_eq!(active[0].versions.len(), 1, "versions must still arrive");

    let retired = rules::list(
        &db.pool,
        account.firm,
        account.client,
        rules::RuleListFilter::Retired,
    )
    .await
    .unwrap();
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].id, gone.id);
    assert_eq!(retired[0].versions.len(), 1, "retired history still loads");

    let all = rules::list(
        &db.pool,
        account.firm,
        account.client,
        rules::RuleListFilter::All,
    )
    .await
    .unwrap();
    assert_eq!(all.len(), 2);
    db.cleanup().await;
}
