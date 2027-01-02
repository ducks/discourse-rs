//! `can_edit_post?` of a post type its reader may not see, however they
//! may edit (spec/lib/guardian/post_guardian_spec.rb).

use crate::common;

use common::{TestDb, config, set_setting, state};
use discourse_rs::config::RailsEnv;
use discourse_rs::guardian::Guardian;
use discourse_rs::session::current::SessionUser;
use discourse_rs::site_settings::SiteSettings;
use discourse_rs::topics::guardian::{PostCtx, TopicCtx};

#[tokio::test]
async fn a_whisper_is_not_edited_by_who_cannot_see_it() {
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    set_setting(&db.pool, "edit_all_post_groups", 20, "10").await;
    set_setting(&db.pool, "edit_wiki_post_allowed_groups", 20, "10").await;
    let (topic_id, post_id): (i32, i32) = sqlx::query_as(
        "SELECT topic_id, id FROM posts WHERE topic_id = 35 ORDER BY post_number LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    for groups in ["10", ""] {
        set_setting(&db.pool, "edit_all_post_groups", 20, groups).await;
        let s = SiteSettings::load(&mut conn, &st.site_setting_defs, &st.config.globals)
            .await
            .unwrap();
        for (post_type, member) in [(1, true), (4, false)] {
            sqlx::query("UPDATE posts SET post_type = $1, wiki = true WHERE id = $2")
                .bind(post_type)
                .bind(post_id)
                .execute(&db.pool)
                .await
                .unwrap();
            for (user_id, may) in [(1, true), (3, member)] {
                let user = SessionUser::load(&mut conn, user_id)
                    .await
                    .unwrap()
                    .unwrap();
                let guardian = Guardian::for_user(&mut conn, &user).await.unwrap();
                let topic = TopicCtx::load(&mut conn, &s, &guardian, topic_id)
                    .await
                    .unwrap()
                    .unwrap();
                let post = PostCtx::load(&mut conn, post_id).await.unwrap().unwrap();
                assert_eq!(
                    guardian
                        .can_edit_post(&s, &topic, &post, true, true)
                        .unwrap(),
                    may,
                    "user {user_id}, type {post_type}, groups {groups:?}"
                );
            }
        }
    }
}
