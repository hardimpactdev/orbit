//! Extension transactions on the Hub database, marked open for the Host's transaction checks.

use std::future::Future;

use crate::{HostResult, Refusal, Transactions};

/// Runs `work` in a Hub SQLite transaction marked open for the Host: a [`crate::Host`] call that must run outside
/// a transaction refuses inside `work` instead of holding the Hub's only database connection.
///
/// The transaction commits when `work` returns `Ok`. When `work` refuses, its writes roll back and the refusal comes
/// back unchanged. Inside an open transaction, `work` runs in a savepoint. Queries on the default connection join the
/// transaction while `work` runs.
///
/// # Errors
///
/// Returns the refusal from `work`, or `database_error` of the failure when the transaction cannot be opened, begun,
/// committed or rolled back.
pub async fn transaction<T, F>(
    database_error: impl FnOnce(laravel::Error) -> Refusal,
    work: F,
) -> HostResult<T>
where
    F: Future<Output = HostResult<T>> + Send,
    T: Send,
{
    let transactions = match laravel::container::resolve::<dyn Transactions>().await {
        Ok(transactions) => transactions,
        Err(error) => return Err(database_error(error)),
    };
    let mut value = None;
    let result = transactions
        .transaction(Box::pin(async {
            let done = work
                .await
                .map_err(|refusal| laravel::Error::new(refusal.status, refusal))?;
            value = Some(done);
            Ok(())
        }))
        .await;
    match (result, value) {
        (Ok(()), Some(value)) => Ok(value),
        (Ok(()), None) => Err(database_error(laravel::Error::msg(
            "the transaction committed without running its work",
        ))),
        (Err(error), _) => Err(match error.downcast_ref::<Refusal>() {
            Some(refusal) => refusal.clone(),
            None => database_error(error),
        }),
    }
}

/// Test support for extension crates whose tests run without the Hub.
#[cfg(feature = "testing")]
pub mod testing {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use laravel::container::Registrar;

    use crate::Transactions;

    /// Plain transactions on the default connection, for tests that run without a Hub Host and its lock map.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct TestTransactions;

    impl Transactions for TestTransactions {
        #[expect(
            clippy::disallowed_methods,
            reason = "tests without a Hub have no lock map to mark"
        )]
        fn transaction<'a>(
            &'a self,
            work: BoxFuture<'a, laravel::Result<()>>,
        ) -> BoxFuture<'a, laravel::Result<()>> {
            Box::pin(laravel::db::transaction(async move |_| work.await))
        }
    }

    /// The identity a test without the Hub's nodes gives the one called `name`, always the same.
    #[must_use]
    pub fn node_id(name: &str) -> String {
        use std::hash::{DefaultHasher, Hash as _, Hasher as _};
        let mut hash = DefaultHasher::new();
        name.hash(&mut hash);
        format!(
            "00000000-0000-4000-8000-{:012x}",
            hash.finish() & 0xffff_ffff_ffff
        )
    }

    /// The node `name` as a caller, with its [`node_id`].
    #[must_use]
    pub fn caller(name: &str) -> crate::Caller {
        crate::Caller::Node {
            id: node_id(name),
            name: name.to_owned(),
        }
    }

    /// The Hub's nodes as an extension's queries read them: who each one is (`id`) and what it is called.
    pub const NODES: [&str; 2] = [
        "CREATE TABLE nodes (id TEXT NOT NULL PRIMARY KEY, name TEXT NOT NULL UNIQUE)",
        "CREATE VIEW node_names (id, name) AS SELECT id, name FROM nodes",
    ];

    /// Makes the keys to `nodes` in the tables an extension's migrations just made reference `nodes.id`, as the Hub's
    /// `node_ids` migration does. The tables are still empty.
    ///
    /// # Errors
    ///
    /// When the database refuses a statement.
    pub async fn reference_node_ids(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
        let read = async |tx: &mut laravel::db::Transaction<'_>, sql: &'static str| {
            tx.query(sql)
                .select()
                .await?
                .iter()
                .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
                .collect::<laravel::Result<Vec<(String, String)>>>()
        };
        let tables = read(
            tx,
            "SELECT name, sql FROM sqlite_schema WHERE type = 'table'
             AND (sql LIKE '%REFERENCES nodes (name)%' OR sql LIKE '%REFERENCES nodes(name)%')",
        )
        .await?;
        let others = read(
            tx,
            "SELECT tbl_name, sql FROM sqlite_schema WHERE type IN ('index', 'trigger') AND sql IS NOT NULL",
        )
        .await?;
        for (table, sql) in &tables {
            let made = sql
                .replace("nodes (name)", "nodes (id)")
                .replace("nodes(name)", "nodes(id)");
            let again = others
                .iter()
                .filter(|(of, _)| of == table)
                .map(|(_, sql)| sql.clone());
            for statement in [format!("DROP TABLE {table}"), made]
                .into_iter()
                .chain(again)
            {
                tx.query(laravel::db::AssertSqlSafe(statement))
                    .statement()
                    .await?;
            }
        }
        Ok(())
    }

    /// Binds [`TestTransactions`] for [`crate::transaction`].
    pub fn register(services: &mut Registrar) {
        services.singleton_as(|_| async {
            let transactions: Arc<dyn Transactions> = Arc::new(TestTransactions);
            Ok(transactions)
        });
    }
}
