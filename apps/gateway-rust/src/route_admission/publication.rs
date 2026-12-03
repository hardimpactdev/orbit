//! Route publication facts qualified before the admission writer is opened.

use laravel::db::AnyTransaction;

use crate::{
    activity_http::NodeRow,
    credential_admission,
    route_publication::{
        caddy::RouteSite,
        catalog::Config,
        change::{self, NodePublication},
        checkout,
        contributions::Contributions,
    },
};

pub struct Publication {
    node: i64,
    contributions: Contributions,
}

impl Publication {
    /// Fetch extension contributions for an already authorized serving Node.
    pub async fn fetch(
        request_id: &str,
        caller: &NodeRow,
        serving: &NodeRow,
    ) -> laravel::Result<Self> {
        let contributions =
            credential_admission::caddy_contributions(request_id, caller.id, serving.id).await?;
        Ok(Self {
            node: serving.id,
            contributions,
        })
    }

    /// Render first publication for a standalone private checkout before its row
    /// exists. The placement is resolved again under the writer.
    pub async fn checkout_create(
        self,
        tx: &mut AnyTransaction<'_>,
        config: Config<'_>,
        instance: i64,
        domain: &str,
    ) -> laravel::Result<NodePublication> {
        let site = checkout::prospective(tx, instance, domain)
            .await?
            .filter(|site| site.node_id == self.node)
            .ok_or_else(|| laravel::abort_with(409, "route.publication_stale"))?;
        self.capture(tx, config, None, vec![site]).await
    }

    /// Build before/after snapshots within the transaction that admits the change.
    pub async fn capture(
        self,
        tx: &mut AnyTransaction<'_>,
        config: Config<'_>,
        previous_domain: Option<&str>,
        desired_sites: Vec<RouteSite>,
    ) -> laravel::Result<NodePublication> {
        change::capture(
            tx,
            self.node,
            config,
            self.contributions,
            previous_domain,
            desired_sites,
        )
        .await
    }
}
