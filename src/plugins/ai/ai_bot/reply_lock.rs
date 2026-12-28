//! `DiscourseAi::AiBot::ReplyLock` (lib/ai_bot/reply_lock.rb): one reply at
//! a time in a topic. Rails' DistributedMutex in Redis is a cached value
//! here. A tool that asks for another reply in the same scope comes with
//! the tools (ROADMAP 202b6).

use std::time::Duration;

use sqlx::PgPool;

/// `validity: 30.minutes`
const VALIDITY_SECONDS: f64 = 30.0 * 60.0;
const RETRY: Duration = Duration::from_millis(100);

pub struct ReplyLock {
    pool: PgPool,
    key: String,
    token: String,
}

impl ReplyLock {
    /// Waits for the lock, or for the one who held it to be past its time.
    pub async fn acquire(pool: &PgPool, key: String) -> Result<ReplyLock, sqlx::Error> {
        let token = format!("{:032x}", rand::random::<u128>());
        loop {
            let taken = sqlx::query(
                "INSERT INTO discourse_rs.cached_values (key, value, expires_at) \
                 VALUES ($1, $2, clock_timestamp() + make_interval(secs => $3)) \
                 ON CONFLICT (key) DO UPDATE \
                   SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at \
                   WHERE discourse_rs.cached_values.expires_at <= clock_timestamp()",
            )
            .bind(&key)
            .bind(&token)
            .bind(VALIDITY_SECONDS)
            .execute(pool)
            .await?;
            if taken.rows_affected() == 1 {
                return Ok(ReplyLock {
                    pool: pool.clone(),
                    key,
                    token,
                });
            }
            tokio::time::sleep(RETRY).await;
        }
    }

    /// Gives it back, unless another has it by now.
    pub async fn release(self) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM discourse_rs.cached_values WHERE key = $1 AND value = $2")
            .bind(&self.key)
            .bind(&self.token)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
