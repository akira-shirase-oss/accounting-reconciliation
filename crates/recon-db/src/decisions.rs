//! The decision log (D-019, D-042): inserting decisions (the trigger assigns `seq`,
//! `prev_hash`, `decided_at` and `record_hash` under the client's chain lock) and walking a
//! chain to verify it.

use recon_domain::decision::{
    BreakKind, ChainBreak, ChainHead, ChainVerifier, DecisionRecord, SubjectKind,
};
use recon_domain::line::ActorKind;
use recon_domain::{ClientId, DecisionId, FirmId};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::DbError;

/// The versions in force, recorded on every decision (D-035). The import profile and its
/// SHA-256 are in each import's own evidence (R1 reads many profiles).
pub fn engine_version() -> String {
    format!(
        "recon {} / fingerprint {} / {} / normalization v{}",
        env!("CARGO_PKG_VERSION"),
        recon_domain::fingerprint::FINGERPRINT_VERSION,
        crate::imports::DOCUMENT_FINGERPRINT_VERSION,
        recon_domain::text::NORMALIZATION_VERSION
    )
}

/// A decision to append.
#[derive(Debug, Clone, Copy)]
pub struct NewDecision<'a> {
    /// The client whose chain it joins.
    pub client: ClientId,
    /// What it is about.
    pub subject_kind: SubjectKind,
    /// The subject's id.
    pub subject_id: Uuid,
    /// The state before (none for a creation).
    pub from_state: Option<&'a str>,
    /// The state after.
    pub to_state: &'a str,
    /// Who.
    pub actor_kind: ActorKind,
    /// Who exactly.
    pub actor_ref: &'a str,
    /// Why.
    pub reason_code: &'a str,
    /// Evidence bytes (canonical JSON).
    pub evidence: &'a [u8],
}

/// Appends a decision inside the caller's transaction; returns its sequence number and
/// hash. The chain lock is held until that transaction ends.
pub async fn insert(
    conn: &mut DecisionTx<'_>,
    firm: FirmId,
    decision: &NewDecision<'_>,
) -> Result<(i64, [u8; 32]), DbError> {
    if !conn.locks(firm, decision.client) {
        return Err(DbError::Inconsistent(
            "a decision for a client whose chain head is not locked".into(),
        ));
    }
    let row = sqlx::query(
        "INSERT INTO recon.decision_log
             (firm_id, client_id, id, subject_kind, subject_id, from_state, to_state,
              actor_kind, actor_ref, reason_code, evidence, engine_version)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING seq, record_hash",
    )
    .bind(firm.as_uuid())
    .bind(decision.client.as_uuid())
    .bind(Uuid::now_v7())
    .bind(decision.subject_kind.code())
    .bind(decision.subject_id)
    .bind(decision.from_state)
    .bind(decision.to_state)
    .bind(decision.actor_kind.code())
    .bind(decision.actor_ref)
    .bind(decision.reason_code)
    .bind(decision.evidence)
    .bind(engine_version())
    .fetch_one(&mut **conn)
    .await?;
    Ok((row.try_get("seq")?, hash32(&row, "record_hash")?))
}

/// One decision row for a bulk insert: [`NewDecision`] minus `client`, which is
/// uniform per call (a bulk insert never mixes chains).
#[derive(Debug, Clone, Copy)]
pub struct DecisionRow<'a> {
    /// What it is about.
    pub subject_kind: SubjectKind,
    /// The subject's id.
    pub subject_id: Uuid,
    /// The state before (none for a creation).
    pub from_state: Option<&'a str>,
    /// The state after.
    pub to_state: &'a str,
    /// Who.
    pub actor_kind: ActorKind,
    /// Who exactly.
    pub actor_ref: &'a str,
    /// Why.
    pub reason_code: &'a str,
    /// Evidence bytes (canonical JSON).
    pub evidence: &'a [u8],
}

/// Appends many decisions for one client in one statement — the high-volume
/// path of import flips, exclusion sweeps, revision accepts and match jobs.
/// `job` links the rows to the match job that caused them, when one did.
/// The chain-head lock assertion is the same as [`insert`]'s.
pub async fn insert_many(
    conn: &mut DecisionTx<'_>,
    firm: FirmId,
    client: ClientId,
    job: Option<Uuid>,
    rows: &[DecisionRow<'_>],
) -> Result<(), DbError> {
    if rows.is_empty() {
        return Ok(());
    }
    if !conn.locks(firm, client) {
        return Err(DbError::Inconsistent(
            "a decision for a client whose chain head is not locked".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO recon.decision_log
             (firm_id, client_id, id, subject_kind, subject_id, from_state, to_state,
              actor_kind, actor_ref, reason_code, evidence, engine_version, job_id)
         SELECT $1, $2, u.id, u.sk, u.sid, u.fs, u.ts, u.ak, u.ar, u.rc, u.ev, $3, $4
           FROM ROWS FROM (
                pg_catalog.unnest($5::uuid[]), pg_catalog.unnest($6::text[]),
                pg_catalog.unnest($7::uuid[]), pg_catalog.unnest($8::text[]),
                pg_catalog.unnest($9::text[]), pg_catalog.unnest($10::text[]),
                pg_catalog.unnest($11::text[]), pg_catalog.unnest($12::text[]),
                pg_catalog.unnest($13::bytea[]))
                AS u(id, sk, sid, fs, ts, ak, ar, rc, ev)",
    )
    .bind(firm.as_uuid())
    .bind(client.as_uuid())
    .bind(engine_version())
    .bind(job)
    .bind(rows.iter().map(|_| Uuid::now_v7()).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|d| d.subject_kind.code())
            .collect::<Vec<_>>(),
    )
    .bind(rows.iter().map(|d| d.subject_id).collect::<Vec<_>>())
    .bind(rows.iter().map(|d| d.from_state).collect::<Vec<_>>())
    .bind(rows.iter().map(|d| d.to_state).collect::<Vec<_>>())
    .bind(rows.iter().map(|d| d.actor_kind.code()).collect::<Vec<_>>())
    .bind(rows.iter().map(|d| d.actor_ref).collect::<Vec<_>>())
    .bind(rows.iter().map(|d| d.reason_code).collect::<Vec<_>>())
    .bind(rows.iter().map(|d| d.evidence).collect::<Vec<_>>())
    .execute(&mut **conn)
    .await?;
    Ok(())
}

fn hash32(row: &PgRow, column: &str) -> Result<[u8; 32], DbError> {
    let bytes: Vec<u8> = row.try_get(column)?;
    bytes
        .try_into()
        .map_err(|_| DbError::Inconsistent(format!("{column} is not 32 bytes")))
}

const COLUMNS: &str = "firm_id, client_id, seq, id, prev_hash, record_hash, subject_kind,
    subject_id, from_state, to_state, actor_kind, actor_ref, reason_code, evidence,
    engine_version, (EXTRACT(EPOCH FROM decided_at) * 1000000)::bigint AS decided_at_micros";

fn record(row: &PgRow) -> Result<DecisionRecord, DbError> {
    Ok(DecisionRecord {
        firm: FirmId::from_uuid(row.try_get("firm_id")?),
        client: ClientId::from_uuid(row.try_get("client_id")?),
        seq: row.try_get("seq")?,
        id: DecisionId::from_uuid(row.try_get("id")?),
        prev_hash: hash32(row, "prev_hash")?,
        record_hash: hash32(row, "record_hash")?,
        subject_kind: row.try_get("subject_kind")?,
        subject_id: row.try_get("subject_id")?,
        from_state: row.try_get("from_state")?,
        to_state: row.try_get("to_state")?,
        actor_kind: row.try_get("actor_kind")?,
        actor_ref: row.try_get("actor_ref")?,
        reason_code: row.try_get("reason_code")?,
        evidence: row.try_get("evidence")?,
        engine_version: row.try_get("engine_version")?,
        decided_at_micros: row.try_get("decided_at_micros")?,
    })
}

/// Up to `limit` records of a client's chain after `after_seq`, in order.
pub async fn page(
    pool: &PgPool,
    firm: FirmId,
    client: ClientId,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<DecisionRecord>, DbError> {
    let mut conn = pool.acquire().await?;
    page_in(&mut conn, firm, client, after_seq, limit).await
}

async fn page_in(
    conn: &mut PgConnection,
    firm: FirmId,
    client: ClientId,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<DecisionRecord>, DbError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM recon.decision_log
          WHERE firm_id = $1 AND client_id = $2 AND seq > $3
          ORDER BY seq LIMIT $4"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(firm.as_uuid())
        .bind(client.as_uuid())
        .bind(after_seq)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(record).collect()
}

/// Every decision about one subject, in chain order.
pub async fn for_subject(
    pool: &PgPool,
    firm: FirmId,
    kind: SubjectKind,
    subject: Uuid,
) -> Result<Vec<DecisionRecord>, DbError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM recon.decision_log
          WHERE firm_id = $1 AND subject_kind = $2 AND subject_id = $3
          ORDER BY seq"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(firm.as_uuid())
        .bind(kind.code())
        .bind(subject)
        .fetch_all(pool)
        .await?;
    rows.iter().map(record).collect()
}

/// Walks a client's whole chain in pages of 5,000 (constant memory), then checks the stored
/// head is its last record, all in one `REPEATABLE READ` snapshot, so decisions committed
/// while it runs are simply not part of what it verifies. `Ok(Err(..))` names the first
/// broken link.
pub async fn verify_chain(
    pool: &PgPool,
    firm: FirmId,
    client: ClientId,
) -> Result<Result<ChainHead, ChainBreak>, DbError> {
    verify_chain_paged(pool, firm, client, 5_000, &[]).await
}

/// [`verify_chain`] with a page size (tests use small pages to widen race windows) and
/// anchors: `(seq, hash)` heads recorded outside the database (D-049). The record at every
/// anchored sequence must exist with the anchored hash.
pub async fn verify_chain_paged(
    pool: &PgPool,
    firm: FirmId,
    client: ClientId,
    page_size: i64,
    anchors: &[(i64, [u8; 32])],
) -> Result<Result<ChainHead, ChainBreak>, DbError> {
    let anchored: std::collections::HashMap<i64, [u8; 32]> = anchors.iter().copied().collect();
    let anchor_break = |seq| ChainBreak {
        seq,
        kind: BreakKind::AnchorMismatch,
    };
    if let Some(hash) = anchored.get(&0)
        && *hash != recon_domain::decision::genesis_hash(firm, client)
    {
        return Ok(Err(anchor_break(0)));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let mut verifier = ChainVerifier::new(firm, client);
    let mut after = 0;
    loop {
        let records = page_in(&mut tx, firm, client, after, page_size).await?;
        let Some(last) = records.last() else { break };
        after = last.seq;
        for r in &records {
            if let Err(broken) = verifier.push(r) {
                return Ok(Err(broken));
            }
            if anchored.get(&r.seq).is_some_and(|h| *h != r.record_hash) {
                return Ok(Err(anchor_break(r.seq)));
            }
        }
    }
    let head = verifier.head();
    if let Some(&beyond) = anchored.keys().filter(|&&seq| seq > head.seq).min() {
        return Ok(Err(anchor_break(beyond)));
    }
    let stored = sqlx::query(
        "SELECT seq, head_hash FROM recon.chain_heads WHERE firm_id = $1 AND client_id = $2",
    )
    .bind(firm.as_uuid())
    .bind(client.as_uuid())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(DbError::NotFound)?;
    tx.commit().await?;
    let stored_seq: i64 = stored.try_get("seq")?;
    if stored_seq != head.seq || hash32(&stored, "head_hash")? != head.hash {
        return Ok(Err(ChainBreak {
            seq: head.seq.saturating_add(1),
            kind: BreakKind::HeadMismatch,
        }));
    }
    Ok(Ok(head))
}

/// Every client's head for `firm`, read in one snapshot with the database clock (what
/// `recon audit anchor` signs).
pub async fn heads(
    pool: &PgPool,
    firm: FirmId,
) -> Result<Vec<(ClientId, ChainHead, i64)>, DbError> {
    let rows = sqlx::query(
        "SELECT client_id, seq, head_hash,
                (EXTRACT(EPOCH FROM pg_catalog.now()) * 1000000)::bigint AS at
           FROM recon.chain_heads WHERE firm_id = $1 ORDER BY client_id",
    )
    .bind(firm.as_uuid())
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok((
                ClientId::from_uuid(r.try_get("client_id")?),
                ChainHead {
                    seq: r.try_get("seq")?,
                    hash: hash32(r, "head_hash")?,
                },
                r.try_get("at")?,
            ))
        })
        .collect()
}

/// Every client of `firm` (for verifying all chains).
pub async fn clients(pool: &PgPool, firm: FirmId) -> Result<Vec<ClientId>, DbError> {
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM recon.clients WHERE firm_id = $1 ORDER BY id")
            .bind(firm.as_uuid())
            .fetch_all(pool)
            .await?;
    Ok(ids.into_iter().map(ClientId::from_uuid).collect())
}

/// Locks the client's chain head inside `conn` — the same row the decision-log
/// chain trigger locks on every insert. Every transaction that will write a
/// decision must hold it *before* its first period-locked write (a line, match
/// or exception row's `FOR KEY SHARE` on the period), so a waiting close or
/// re-evaluation can never form a cycle: the writer waits on the chain it would
/// need anyway, holding nothing (S2-A). The table is not granted to the app
/// role; 0014's definer function carries the lock.
pub(crate) async fn chain_heads_lock(
    conn: &mut PgConnection,
    firm: FirmId,
    client: ClientId,
) -> Result<(), DbError> {
    sqlx::query("SELECT recon.chain_heads_lock($1, $2)")
        .bind(firm.as_uuid())
        .bind(client.as_uuid())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// A transaction that will write at least one decision. `begin` is the only way
/// to obtain it, and it locks the chain head before anything else — one lock
/// order for every decision writer (S2-A). `Deref` exposes the connection so
/// call sites keep their `&mut *tx` shape.
pub struct DecisionTx<'a> {
    tx: sqlx::Transaction<'a, sqlx::Postgres>,
    /// Every (firm, client) whose chain head this transaction has locked —
    /// [`insert`] refuses a decision for any other pair, so a writer that
    /// skipped the lock fails loudly instead of silently breaking the order.
    locked: std::collections::HashSet<(uuid::Uuid, uuid::Uuid)>,
}

impl<'a> DecisionTx<'a> {
    /// Begins the transaction and takes the chain-head lock first.
    pub async fn begin(pool: &PgPool, firm: FirmId, client: ClientId) -> Result<Self, DbError> {
        let mut tx = pool.begin().await?;
        chain_heads_lock(&mut tx, firm, client).await?;
        Ok(Self::new(tx, firm, client))
    }

    /// A transaction with no chain locks yet; [`Self::lock_more`] adds each
    /// (firm, client) before its first write. For writers whose set is not one
    /// pair (the sweeper): [`insert`] still refuses an unlocked client.
    pub async fn begin_multi(pool: &PgPool) -> Result<Self, DbError> {
        let tx = pool.begin().await?;
        Ok(Self {
            tx,
            locked: std::collections::HashSet::new(),
        })
    }

    /// Locks another client's chain head inside this transaction (callers
    /// touching more than one client lock them in a deterministic order).
    pub async fn lock_more(&mut self, firm: FirmId, client: ClientId) -> Result<(), DbError> {
        chain_heads_lock(&mut self.tx, firm, client).await?;
        self.locked.insert((firm.as_uuid(), client.as_uuid()));
        Ok(())
    }

    fn new(tx: sqlx::Transaction<'a, sqlx::Postgres>, firm: FirmId, client: ClientId) -> Self {
        let mut locked = std::collections::HashSet::new();
        locked.insert((firm.as_uuid(), client.as_uuid()));
        Self { tx, locked }
    }

    /// Whether `(firm, client)`'s chain is locked here.
    pub fn locks(&self, firm: FirmId, client: ClientId) -> bool {
        self.locked.contains(&(firm.as_uuid(), client.as_uuid()))
    }

    /// Adopts an already-begun transaction whose first period-locked write has
    /// not happened yet, taking the chain-head lock now. For sites that must
    /// learn `firm`/`client` inside the transaction (an import row's lock is
    /// not a period lock, so taking it first is still one order).
    pub async fn adopt(
        mut tx: sqlx::Transaction<'a, sqlx::Postgres>,
        firm: FirmId,
        client: ClientId,
    ) -> Result<Self, DbError> {
        chain_heads_lock(&mut tx, firm, client).await?;
        Ok(Self::new(tx, firm, client))
    }

    /// The inner transaction for helpers that take `&mut Transaction`.
    pub fn tx_mut(&mut self) -> &mut sqlx::Transaction<'a, sqlx::Postgres> {
        &mut self.tx
    }

    /// Commits.
    pub async fn commit(self) -> Result<(), DbError> {
        self.tx.commit().await?;
        Ok(())
    }

    /// Rolls back explicitly (dropping does the same).
    pub async fn rollback(self) -> Result<(), DbError> {
        self.tx.rollback().await?;
        Ok(())
    }
}

impl std::ops::Deref for DecisionTx<'_> {
    type Target = PgConnection;
    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

impl std::ops::DerefMut for DecisionTx<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.tx
    }
}
