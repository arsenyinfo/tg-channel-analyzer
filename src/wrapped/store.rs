use super::{
    generate::{self, Report, EXP},
    posts, Result,
};
use crate::localization::Lang;
use deadpool_postgres::Pool;
use std::time::Duration;

pub(super) struct Card {
    pub token: String,
    pub channel: String,
    pub lang: Lang,
    pub report: Report,
    pub free_slot: usize,
    pub open: bool,
}

const ACCESS: &str = "SELECT r.channel,r.lang,r.report,EXISTS(
    SELECT FROM wrapped_cards paid JOIN wrapped_runs prior ON prior.id=paid.run_id
    WHERE paid.user_id=c.user_id AND paid.unlocked_at IS NOT NULL
    AND prior.channel=r.channel AND (prior.lang=r.lang OR prior.status='invalidated'
        OR (r.report->>'language_mode'='auto' AND prior.report->>'language_mode' IS NULL))
    AND prior.experiment IN ('wrapped-2026-v1','wrapped-2026-v2')
), c.free_slot FROM wrapped_cards c JOIN wrapped_runs r ON r.id=c.run_id
WHERE c.token=$1 AND c.user_id=$2";

pub(super) async fn card(pool: &Pool, uid: i32, token: &str) -> Result<Card> {
    let row = pool.get().await?.query_one(ACCESS, &[&token, &uid]).await?;
    let lang = Lang::from_code(Some(row.get(1)));
    let cached: Option<serde_json::Value> = row.try_get(2)?;
    let mut report: Report = serde_json::from_value(cached.ok_or("wrapped invalidated")?)?;
    if report.awards.len() == 4 && !report.free.is_empty() {
        report.awards.insert(
            0,
            generate::Award {
                category: "legacy".into(),
                title: super::tr(lang, "Год в одной фразе", "Your year in one line").into(),
                body: std::mem::take(&mut report.free),
                receipt: report.receipt.take(),
                ids: vec![],
            },
        );
    }
    if report.awards.len() != 5 {
        return Err("invalid cached Wrapped".into());
    }
    Ok(Card {
        token: token.into(),
        channel: row.get(0),
        lang,
        report,
        free_slot: row.get::<_, i16>(4) as usize,
        open: row.get(3),
    })
}

enum Slot {
    Discover,
    Choose,
    Cached(i64),
    Generate(i64),
}

const RESERVE: f64 = 0.13;

async fn budget_available(db: &impl deadpool_postgres::GenericClient) -> Result<bool> {
    let limit = std::env::var("WRAPPED_BUDGET_USD")
        .unwrap_or_else(|_| "100".into())
        .parse::<f64>()?;
    let used: f64 = db
        .query_one(
            "SELECT COALESCE(sum(reserved_usd),0) FROM wrapped_runs WHERE experiment IN ($1,'wrapped-2026-v1')",
            &[&EXP],
        )
        .await?
        .get(0);

    let available = limit.is_finite() && used + RESERVE <= limit;
    let (state, label) = if available {
        ("resolved", "available")
    } else {
        ("firing", "exhausted; new generations paused")
    };
    crate::utils::alert::emit(
        "wrapped-budget",
        state,
        &format!("Wrapped budget {label}: ${used:.3} used/reserved, ${limit:.2} limit."),
    );
    Ok(available)
}

pub async fn report_budget(pool: &Pool) {
    let result: Result<bool> = async {
        let db = pool.get().await?;
        budget_available(&db).await
    }
    .await;
    if result.is_err() {
        crate::utils::alert::emit("wrapped-check", "event", "Cannot read Wrapped budget");
    }
}

async fn reserve(
    pool: &Pool,
    uid: i32,
    channel: &str,
    lang: Option<Lang>,
    model: &str,
) -> Result<Slot> {
    let mut db = pool.get().await?;
    let tx = db.transaction().await?;
    // Only serialize the reservation, never hold a transaction over network calls.
    tx.query_one("SELECT pg_advisory_xact_lock(7623417992)", &[])
        .await?;
    tx.execute("UPDATE wrapped_runs SET status='failed' WHERE status='running' AND created_at<now()-interval '6 minutes'",&[]).await?;
    let code = lang.map(|l| if l == Lang::Ru { "ru" } else { "en" });
    let rows = tx
        .query(
            "SELECT id,status,lang,report->>'language_mode' FROM wrapped_runs
        WHERE experiment=$1 AND channel=$2 AND status IN ('running','ready') ORDER BY id DESC",
            &[&EXP, &channel],
        )
        .await?;
    for row in &rows {
        let mode = row.get::<_, Option<&str>>(3);
        if let Some(code) = code {
            if row.get::<_, &str>(2) != code {
                continue;
            }
        } else if mode == Some("choice") {
            return Ok(Slot::Choose);
        } else if mode != Some("auto") && row.get::<_, &str>(1) == "ready" {
            continue;
        }
        if row.get::<_, &str>(1) != "ready" {
            return Err("already running".into());
        }
        tx.commit().await?;
        return Ok(Slot::Cached(row.get(0)));
    }
    // Older reports have no detection metadata. They may still be cache hits.
    if lang.is_none() && !rows.is_empty() {
        return Ok(Slot::Discover);
    }
    if !budget_available(&tx).await? {
        return Err("budget exhausted".into());
    }
    let recent:i64=tx.query_one("SELECT count(*) FROM wrapped_runs WHERE requester=$1 AND status<>'invalidated' AND created_at>now()-interval '24 hours'",&[&uid]).await?.get(0);
    if recent >= 3 {
        return Err("daily limit".into());
    }
    let Some(lang) = code else {
        return Ok(Slot::Discover);
    };
    let id = tx
        .query_one(
            "INSERT INTO wrapped_runs(experiment,channel,lang,model,requester,reserved_usd)
        VALUES($1,$2,$3,$4,$5,$6) RETURNING id",
            &[&EXP, &channel, &lang, &model, &uid, &RESERVE],
        )
        .await?
        .get(0);
    tx.commit().await?;
    Ok(Slot::Generate(id))
}

pub(super) async fn issue(
    pool: &Pool,
    uid: i32,
    channel: &str,
    choice: Option<Lang>,
) -> Result<Option<Card>> {
    let model = generate::model(channel);
    let mut slot = reserve(pool, uid, channel, choice, model).await?;
    let mut history = None;
    let mut lang = choice;
    if matches!(slot, Slot::Discover) {
        let all = tokio::time::timeout(Duration::from_secs(180), posts::history(channel)).await??;
        lang = posts::language(&all);
        if lang.is_none() {
            return Ok(None);
        }
        history = Some(all);
        slot = reserve(pool, uid, channel, lang, model).await?;
    }
    let run = match slot {
        Slot::Choose => return Ok(None),
        Slot::Discover => return Err("missing language".into()),
        Slot::Cached(id) => {
            if history.is_some() {
                pool.get().await?.execute("UPDATE wrapped_runs SET report=jsonb_set(report,'{language_mode}',to_jsonb('auto'::text)) WHERE id=$1 AND status='ready'",&[&id]).await?;
            }
            id
        }
        Slot::Generate(id) => {
            let mut attempted = false;
            let result = tokio::time::timeout(Duration::from_secs(300), async {
                let all = match history {
                    Some(all) => all,
                    None => posts::history(channel).await?,
                };
                generate::generate(
                    channel,
                    lang.ok_or("missing language")?,
                    model,
                    all,
                    &mut attempted,
                )
                .await
            })
            .await;
            let (report, usage, price) = match result {
                Ok(Ok(v)) => v,
                other => {
                    pool.get()
                        .await?
                        .execute(
                            "UPDATE wrapped_runs SET status='failed',
                             reserved_usd=CASE WHEN $2 THEN reserved_usd ELSE 0 END WHERE id=$1",
                            &[&id, &attempted],
                        )
                        .await?;
                    report_budget(pool).await;
                    return Err(match other {
                        Err(_) => "Wrapped timeout".into(),
                        Ok(Err(e)) => e,
                        Ok(Ok(_)) => unreachable!(),
                    });
                }
            };
            let mut json = serde_json::to_value(report)?;
            json["language_mode"] = if choice.is_some() { "choice" } else { "auto" }.into();
            pool.get()
                .await?
                .query_one(
                    "UPDATE wrapped_runs SET report=$2,usage=$3,reserved_usd=$4,status='ready'
                WHERE id=$1 AND status='running' RETURNING id",
                    &[&id, &json, &usage, &price],
                )
                .await?;
            report_budget(pool).await;
            id
        }
    };
    let slot = (u16::from_be_bytes(generate::seed(&format!("{uid}:{channel}"))[..2].try_into()?)
        % 5) as i16;
    let token = format!("{:032x}", rand::random::<u128>());
    let token: String = pool
        .get()
        .await?
        .query_one(
            "INSERT INTO wrapped_cards(token,run_id,user_id,free_slot) VALUES($1,$2,$3,$4)
        ON CONFLICT(run_id,user_id) DO UPDATE SET run_id=excluded.run_id RETURNING token",
            &[&token, &run, &uid, &slot],
        )
        .await?
        .get(0);
    card(pool, uid, &token).await.map(Some)
}

// A Stars invoice buys one credit and spends it in the same transaction.
// A second distinct charge racing an unlock leaves the extra credit usable.
pub async fn unlock(pool: &Pool, uid: i32, token: &str, charge: Option<&str>) -> Result<bool> {
    let mut db = pool.get().await?;
    let tx = db.transaction().await?;
    // Serialize purchases even when the same user has both old and new invoices.
    tx.query_one("SELECT id FROM users WHERE id=$1 FOR UPDATE", &[&uid])
        .await?;
    let open: bool = tx.query_one(ACCESS, &[&token, &uid]).await?.get(3);
    let method = if let Some(charge) = charge {
        let payload = format!("wrap:{token}");
        let new=tx.execute("INSERT INTO payments(telegram_payment_charge_id,user_id,credits,stars_amount,invoice_payload)
            VALUES($1,$2,1,100,$3) ON CONFLICT(telegram_payment_charge_id) DO NOTHING",&[&charge,&uid,&payload]).await?;
        if new == 0 {
            return Ok(open);
        }
        if open {
            tx.execute(
                "UPDATE users SET analysis_credits=analysis_credits+1,updated_at=now() WHERE id=$1",
                &[&uid],
            )
            .await?;
        }
        "stars"
    } else {
        if open {
            return Ok(true);
        }
        if tx.execute("UPDATE users SET analysis_credits=analysis_credits-1,updated_at=now() WHERE id=$1 AND analysis_credits>0",&[&uid]).await?==0{return Ok(false)}
        "credit"
    };
    if !open {
        tx.execute(
            "UPDATE wrapped_cards SET unlocked_at=now(),paid_with=$2 WHERE token=$1",
            &[&token, &method],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}
