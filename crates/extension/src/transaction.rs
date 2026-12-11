//! Extension transactions on the Gateway database, marked open for the Host's transaction checks.

use std::future::Future;

use crate::{HostResult, Refusal, Transactions};

/// Runs `work` in a Gateway SQLite transaction marked open for the Host: a [`crate::Host`] call that must run outside
/// a transaction refuses inside `work` instead of holding the Gateway's only database connection.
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

/// Test support for extension crates whose tests run without the Gateway.
#[cfg(feature = "testing")]
pub mod testing {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use laravel::container::Registrar;

    use crate::Transactions;

    /// Plain transactions on the default connection, for tests that run without a Gateway Host and its lock map.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct TestTransactions;

    impl Transactions for TestTransactions {
        #[expect(
            clippy::disallowed_methods,
            reason = "tests without a Gateway have no lock map to mark"
        )]
        fn transaction<'a>(
            &'a self,
            work: BoxFuture<'a, laravel::Result<()>>,
        ) -> BoxFuture<'a, laravel::Result<()>> {
            Box::pin(laravel::db::transaction(async move |_| work.await))
        }
    }

    /// Binds [`TestTransactions`] for [`crate::transaction`].
    pub fn register(services: &mut Registrar) {
        services.singleton_as(|_| async {
            let transactions: Arc<dyn Transactions> = Arc::new(TestTransactions);
            Ok(transactions)
        });
    }
}
