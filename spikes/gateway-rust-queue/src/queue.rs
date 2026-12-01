//! Laravel's Redis queue protocol (Illuminate\Queue\RedisQueue + LuaScripts), byte-for-byte: the same keys, Lua
//! scripts and reservation scores, so PHP and Rust producers and consumers can share one queue.

use anyhow::Result;
use redis::aio::MultiplexedConnection;
use redis::{AsyncCommands, Script};

const MIGRATE: &str = r"
local val = redis.call('zrangebyscore', KEYS[1], '-inf', ARGV[1], 'limit', 0, ARGV[2])
if(next(val) ~= nil) then
    redis.call('zremrangebyrank', KEYS[1], 0, #val - 1)
    for i = 1, #val, 100 do
        redis.call('rpush', KEYS[2], unpack(val, i, math.min(i+99, #val)))
        for j = i, math.min(i+99, #val) do
            redis.call('rpush', KEYS[3], 1)
        end
    end
end
return val
";

const POP: &str = r"
local job = redis.call('lpop', KEYS[1])
local reserved = false
if(job ~= false) then
    reserved = cjson.decode(job)
    reserved['attempts'] = reserved['attempts'] + 1
    reserved = cjson.encode(reserved)
    redis.call('zadd', KEYS[2], ARGV[1], reserved)
    redis.call('lpop', KEYS[3])
end
return {job, reserved}
";

/// One reserved job: the raw payload as pushed and the reserved copy whose ZREM acknowledges it.
#[derive(Debug)]
pub struct Reserved {
    pub queue: String,
    pub reserved: String,
}

/// A queue on Laravel's `redis` driver, keyed as `<prefix>queues:<name>`.
#[derive(Debug, Clone)]
pub struct LaravelQueue {
    pub prefix: String,
    pub retry_after: u64,
    pub block_for: f64,
    pub migration_batch: i64,
}

fn now() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

impl LaravelQueue {
    fn key(&self, queue: &str) -> String {
        format!("{}queues:{}", self.prefix, queue)
    }

    /// RedisQueue::pop(): migrate due delayed and expired reservations, pop with Lua, else BLPOP the notify list once.
    pub async fn pop(&self, con: &mut MultiplexedConnection, queue: &str) -> Result<Option<Reserved>> {
        let key = self.key(queue);
        let migrate = Script::new(MIGRATE);
        for from in [format!("{key}:delayed"), format!("{key}:reserved")] {
            let _: redis::Value = migrate.key(&from).key(&key).key(format!("{key}:notify")).arg(now()).arg(self.migration_batch).invoke_async(con).await?;
        }
        if let Some(job) = self.retrieve(con, &key, queue).await? {
            return Ok(Some(job));
        }
        if self.block_for > 0.0 {
            let woke: Option<(String, String)> = con.blpop(format!("{key}:notify"), self.block_for).await?;
            if woke.is_some() {
                return self.retrieve(con, &key, queue).await;
            }
        }
        Ok(None)
    }

    async fn retrieve(&self, con: &mut MultiplexedConnection, key: &str, queue: &str) -> Result<Option<Reserved>> {
        let (job, reserved): (Option<String>, Option<String>) = Script::new(POP)
            .key(key)
            .key(format!("{key}:reserved"))
            .key(format!("{key}:notify"))
            .arg(now() + self.retry_after)
            .invoke_async(con)
            .await?;
        Ok(match (job, reserved) {
            (Some(_), Some(reserved)) => Some(Reserved { queue: queue.to_owned(), reserved }),
            _ => None,
        })
    }

    /// RedisQueue::deleteReserved(): the acknowledgement.
    pub async fn delete_reserved(&self, con: &mut MultiplexedConnection, job: &Reserved) -> Result<()> {
        let _: i64 = con.zrem(format!("{}:reserved", self.key(&job.queue)), &job.reserved).await?;
        Ok(())
    }
}
