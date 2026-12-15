use super::TestDatabase;
use tg_main::wrapped::unlock;

#[tokio::test]
async fn wrapped_unlock_is_atomic_and_bound_to_recipient() {
    let db = TestDatabase::create_fresh().await.unwrap();
    let client = db.pool.get().await.unwrap();
    client.batch_execute("INSERT INTO users(id,telegram_user_id,analysis_credits) VALUES(801,801,1),(802,802,0);
        INSERT INTO wrapped_runs(id,channel,lang,experiment,model,requester,reserved_usd,status,report)
        VALUES(1,'sample','en','wrapped-2026-v1','terra',801,0.01,'ready','{}');
        INSERT INTO wrapped_cards(token,run_id,user_id,delivered_at)
        VALUES('a',1,801,now()-interval '10 days'),('b',1,802,now()-interval '10 days')").await.unwrap();
    assert!(unlock(&db.pool, 801, "b", None).await.is_err());
    let (a, b) = tokio::join!(
        unlock(&db.pool, 801, "a", None),
        unlock(&db.pool, 801, "a", None)
    );
    assert!(a.unwrap() && b.unwrap());
    assert!(!unlock(&db.pool, 802, "b", None).await.unwrap());
    for _ in 0..2 {
        assert!(unlock(&db.pool, 802, "b", Some("charge1")).await.unwrap())
    }
    let row=client.query_one("SELECT sum(analysis_credits), (SELECT count(*) FROM payments) FROM users WHERE id IN (801,802)",&[]).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 0);
    assert_eq!(row.get::<_, i64>(1), 1);
    assert!(unlock(&db.pool, 802, "b", Some("charge2")).await.unwrap());
    assert_eq!(
        client
            .query_one("SELECT analysis_credits FROM users WHERE id=802", &[])
            .await
            .unwrap()
            .get::<_, i32>(0),
        1
    );
    client.batch_execute("INSERT INTO wrapped_runs(id,channel,lang,experiment,model,requester,reserved_usd,status,report)
        VALUES(2,'sample','en','wrapped-2026-v2','terra',801,0.01,'ready','{}');
        INSERT INTO wrapped_cards(token,run_id,user_id,free_slot,delivered_at)
        VALUES('c',2,802,3,now()-interval '10 days')").await.unwrap();
    assert!(unlock(&db.pool, 802, "c", None).await.unwrap());
    // The channel language can differ from an older paid edition's UI language.
    client.batch_execute(r#"INSERT INTO wrapped_runs(id,channel,lang,experiment,model,requester,reserved_usd,status,report)
        VALUES(5,'sample','ru','wrapped-2026-v2','terra',801,0.01,'ready','{"language_mode":"auto"}');
        INSERT INTO wrapped_cards(token,run_id,user_id) VALUES('auto-ru',5,802)"#).await.unwrap();
    assert!(unlock(&db.pool, 802, "auto-ru", None).await.unwrap());
    client.batch_execute("UPDATE wrapped_runs SET status='invalidated',report=NULL WHERE id=1;
        INSERT INTO wrapped_runs(id,channel,lang,experiment,model,requester,reserved_usd,status,report)
        VALUES(3,'sample','ru','wrapped-2026-v1','terra',801,0.01,'ready','{}'),
              (4,'sample','en','wrapped-2026-v1','terra',801,0.01,'ready','{}');
        INSERT INTO wrapped_cards(token,run_id,user_id) VALUES('ru',3,802)").await.unwrap();
    assert!(unlock(&db.pool, 802, "ru", None).await.unwrap());
    assert_eq!(
        client
            .query_one("SELECT analysis_credits FROM users WHERE id=802", &[])
            .await
            .unwrap()
            .get::<_, i32>(0),
        1
    );
    client
        .query(include_str!("../../src/wrapped/report.sql"), &[])
        .await
        .unwrap();
    drop(client);
    db.cleanup().await.unwrap();
}
