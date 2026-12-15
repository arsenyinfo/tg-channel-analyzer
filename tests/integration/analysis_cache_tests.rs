use super::TestDatabase;
use tg_main::{
    analysis::MessageDict,
    cache::{AnalysisResult, CacheManager},
    prompts::analysis::generate_analysis_prompt,
};

#[tokio::test]
async fn unusable_history_never_becomes_a_hit() {
    let db = TestDatabase::create_fresh().await.unwrap();
    let cache = CacheManager::new(db.pool.clone());
    let channel = "@empty";
    let mut messages = vec![];
    for body in [None, Some("  \n"), Some("text")] {
        messages.push(MessageDict {
            date: None,
            message: body.map(String::from),
            images: Some(vec!["photo".into()]),
        });
    }
    for n in 0..3 {
        assert!(generate_analysis_prompt(&messages[..n]).is_err());
        cache
            .save_channel_messages(channel, &messages[..n])
            .await
            .unwrap();
        assert!(cache.load_channel_messages(channel).await.is_none());
        let client = db.pool.get().await.unwrap();
        client.execute("INSERT INTO channel_messages(channel_name,messages_data) VALUES($1,$2) ON CONFLICT(channel_name) DO UPDATE SET messages_data=excluded.messages_data",&[&channel,&serde_json::to_value(&messages[..n]).unwrap()]).await.unwrap();
        assert!(cache.load_channel_messages(channel).await.is_none());
    }
    cache
        .save_channel_messages(channel, &messages)
        .await
        .unwrap();
    cache.save_channel_messages(channel, &[]).await.unwrap();
    let hit = cache.load_channel_messages(channel).await.unwrap();
    assert_eq!(hit.len(), 1);
    assert_eq!(hit[0].message.as_deref(), Some("text"));
    drop(cache);
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn photo_only_posts_survive_history_cache_but_not_text_only_prompts() {
    let db = TestDatabase::create_fresh().await.unwrap();
    let cache = CacheManager::new(db.pool.clone());
    let rows = vec![MessageDict {
        date: None,
        message: None,
        images: Some(vec!["post:channel/42".into()]),
    }];
    cache
        .save_channel_messages("@channel", &rows)
        .await
        .unwrap();
    let hit = cache.load_channel_messages("@channel").await.unwrap();
    assert_eq!(hit[0].images, rows[0].images);
    assert!(generate_analysis_prompt(&hit).is_err());
    drop(cache);
    db.cleanup().await.unwrap();
}

#[tokio::test]
async fn regenerated_result_repairs_partial_cache() {
    let db = TestDatabase::create_fresh().await.unwrap();
    let cache = CacheManager::new(db.pool.clone());
    let mut r = AnalysisResult {
        professional: Some("pro".into()),
        personal: None,
        roast: Some("  ".into()),
        quotes: Default::default(),
        messages_count: 1,
    };
    cache.save_llm_result("partial", &r).await.unwrap();
    let hit = cache.load_llm_result("partial").await.unwrap();
    assert!(!hit.has_section("personal"));
    assert!(!hit.has_section("roast"));
    assert!(hit.has_section("professional"));
    r.personal = Some("personal".into());
    r.roast = Some("roast".into());
    cache.save_llm_result("partial", &r).await.unwrap();
    assert!(cache
        .load_llm_result("partial")
        .await
        .unwrap()
        .has_section("roast"));
    drop(cache);
    db.cleanup().await.unwrap();
}
