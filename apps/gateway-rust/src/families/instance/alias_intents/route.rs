use laravel::db::AnyTransaction;

use crate::route_publication::{
    catalog::{Config, StoredCatalog},
    certificates::{self, CertificateNode, PublicRoot, RouteLeaf},
    checkout,
    contributions::Contributions,
};

/// The capture inputs available before the Instance writer opens. The
/// contribution RPC runs before this value is handed to transaction admission.
#[allow(
    dead_code,
    reason = "The Conn alias HTTP handlers prepare publication facts"
)]
pub(crate) struct StandaloneCapture<'a> {
    pub(crate) config: Config<'a>,
    pub(crate) contributions: Contributions,
    pub(crate) certificate_node: CertificateNode<'a>,
    pub(crate) root: &'a PublicRoot,
    pub(crate) pools: Vec<(String, String)>,
    pub(crate) ssh: crate::route_plan::Ssh,
    pub(crate) probe_ssh: crate::route_plan::Ssh,
}

impl StandaloneCapture<'_> {
    #[allow(
        dead_code,
        reason = "The Conn aliases compose the resulting Route payload"
    )]
    pub(crate) async fn plan(
        self,
        tx: &mut AnyTransaction<'_>,
        route: i64,
        instance: i64,
    ) -> laravel::Result<Option<serde_json::Map<String, serde_json::Value>>> {
        let captured = renders(
            tx,
            route,
            instance,
            self.config,
            self.contributions,
            &self.certificate_node,
            self.root,
        )
        .await?;
        captured
            .map(|captured| {
                captured.plan(
                    route,
                    instance,
                    self.root,
                    self.pools,
                    self.ssh,
                    self.probe_ssh,
                )
            })
            .transpose()
    }
}

#[allow(
    dead_code,
    reason = "The Conn alias HTTP handlers select publication placement"
)]
pub(crate) enum Capture<'a> {
    Standalone(StandaloneCapture<'a>),
    Cluster(ClusterCapture<'a>),
}

impl Capture<'_> {
    pub(crate) async fn plan(
        self,
        tx: &mut AnyTransaction<'_>,
        route: i64,
        instance: i64,
    ) -> laravel::Result<Option<serde_json::Map<String, serde_json::Value>>> {
        match self {
            Self::Standalone(capture) => capture.plan(tx, route, instance).await,
            Self::Cluster(capture) => capture.plan(tx, route, instance).await,
        }
    }
}

#[allow(
    dead_code,
    reason = "The Conn aliases supply the admitted cluster and VPN Nodes"
)]
pub(crate) struct ClusterCapture<'a> {
    pub(crate) config: Config<'a>,
    pub(crate) root: &'a PublicRoot,
    pub(crate) workload: i64,
    pub(crate) router: i64,
    pub(crate) nodes: Vec<ClusterNodeCapture<'a>>,
    pub(crate) probe_ssh: crate::route_plan::Ssh,
    pub(crate) before_dns: Vec<crate::route_publication::dns::Site<'a>>,
    pub(crate) dns_contributions: Vec<crate::route_publication::dns::Hostname>,
}

pub(crate) struct ClusterNodeCapture<'a> {
    pub(crate) contributions: Contributions,
    pub(crate) certificate_node: Option<CertificateNode<'a>>,
    pub(crate) pools: Vec<(String, String)>,
    pub(crate) ssh: crate::route_plan::Ssh,
    pub(crate) before_lan: Vec<crate::route_plan::ClusterLan>,
    pub(crate) after_lan: Vec<crate::route_plan::ClusterLan>,
    pub(crate) publishes_dns: bool,
}

impl ClusterCapture<'_> {
    async fn plan(
        mut self,
        tx: &mut AnyTransaction<'_>,
        route: i64,
        instance: i64,
    ) -> laravel::Result<Option<serde_json::Map<String, serde_json::Value>>> {
        use crate::route_plan::{self, Caddy, ClusterNode, Clustered, Input, Snapshot};
        use crate::route_publication::{catalog_app, dns};

        let invalid = || crate::engine::fail("engine.instance_plan_mismatch");
        let Some((domain, published, actual_router)) = tx
            .query(
                "select r.domain,r.sites_published,
            (select node_id from node_roles where role='router' and status='active'
             and cluster_id=r.cluster_id order by id limit 1) as router
            from routes r join route_targets t on t.route_id=r.id
            join instances i on i.id=t.instance_id
            where r.id=? and t.instance_id=? and i.node_id=? and r.kind='app'
              and r.publication='private' and r.cluster_id is not null
              and (select count(*) from route_targets where route_id=r.id)=1",
            )
            .bind(route)
            .bind(instance)
            .bind(self.workload)
            .select_one_as::<(String, bool, Option<i64>)>()
            .await?
        else {
            return Err(invalid());
        };
        if published {
            return Ok(None);
        }
        if actual_router != Some(self.router) {
            return Err(invalid());
        }
        let mut projected = Vec::new();
        for id in [self.workload, self.router] {
            let sites = catalog_app::capture_prospective(tx, route, id).await?;
            let [site] = sites.as_slice() else {
                return Err(route_plan::unavailable());
            };
            if site.public_listener || site.scope.is_empty() || site.domain != domain {
                return Err(route_plan::unavailable());
            }
            projected.push(sites.into_iter().next().ok_or_else(invalid)?);
        }
        let mut after_dns = self
            .before_dns
            .iter()
            .filter(|site| site.domain != domain)
            .map(|site| dns::Site {
                domain: site.domain,
                node: site.node,
                proxy: site.proxy,
                secondary: site.secondary,
            })
            .collect::<Vec<_>>();
        after_dns.extend(projected.iter().map(|site| dns::Site {
            domain: &domain,
            node: site.node_id,
            proxy: site.local_http_upstream.is_some() || !site.upstreams.is_empty(),
            secondary: false,
        }));

        let vpn = tx
            .query(
                "select n.id from nodes n where n.status='active' and exists (
            select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active'
        ) order by n.id",
            )
            .select_as::<Vpn>()
            .await?;
        let mut prepared_vpn = self
            .nodes
            .iter()
            .filter(|node| node.publishes_dns)
            .map(|node| node.ssh.target.node_id)
            .collect::<Vec<_>>();
        prepared_vpn.sort_unstable();
        if !vpn.iter().map(|node| node.id).eq(prepared_vpn) {
            return Err(invalid());
        }

        let mut leaves = Vec::new();
        let mut nodes = Vec::new();
        let mut root_input = None;
        self.nodes.sort_by_key(|node| {
            if node.ssh.target.node_id == self.workload {
                0
            } else {
                1
            }
        });
        for node in self.nodes {
            let id = node.ssh.target.node_id;
            let catalog =
                StoredCatalog::capture_with_contributions(tx, id, self.config, node.contributions)
                    .await?;
            let before_caddy: Caddy = serde_json::from_value(catalog.render_stored()?)?;
            let mut candidates = catalog.routes().to_vec();
            candidates.retain(|site| site.domain != domain);
            if let Some(site) = projected.iter().find(|site| site.node_id == id) {
                let certificate = node
                    .certificate_node
                    .as_ref()
                    .filter(|certificate| certificate.id == id)
                    .ok_or_else(invalid)?;
                let leaf = certificates::route_leaf(
                    certificate,
                    site.leaf_scope().ok_or_else(invalid)?,
                    &domain,
                    self.root,
                )?;
                if id == self.workload {
                    root_input = Some((
                        serde_json::to_value(&node.ssh)?,
                        serde_json::to_value(&leaf)?,
                        serde_json::to_value(&before_caddy)?,
                    ));
                }
                leaves.push(leaf);
                candidates.push(site.clone());
            }
            let mut before = Snapshot {
                caddy: before_caddy,
                pools: node.pools.clone(),
                dns: None,
                certificate_scopes: Vec::new(),
            };
            let mut after = Snapshot {
                caddy: serde_json::from_value(catalog.render(&candidates, &catalog.certificates)?)?,
                pools: node.pools,
                dns: None,
                certificate_scopes: Vec::new(),
            };
            if node.publishes_dns {
                before
                    .capture_private_dns(tx, id, &self.before_dns, &self.dns_contributions)
                    .await?;
                after
                    .capture_private_dns(tx, id, &after_dns, &self.dns_contributions)
                    .await?;
            }
            let mut before_scopes = catalog
                .routes()
                .iter()
                .filter_map(|site| site.leaf_scope().map(str::to_owned))
                .collect::<Vec<_>>();
            before_scopes.sort();
            before_scopes.dedup();
            nodes.push(ClusterNode {
                before,
                after,
                ssh: node.ssh,
                before_scopes,
                before_lan: node.before_lan,
                after_lan: node.after_lan,
            });
        }
        let (ssh, leaf, caddy) = root_input.ok_or_else(invalid)?;
        let input = Input {
            route,
            instance,
            domain,
            checkout: String::new(),
            relative_root: String::new(),
            application: String::new(),
            laravel: false,
            container: true,
            wake: false,
            serving_nodes: vec![self.workload, self.router],
            ingress: None,
            readonly_vpn: None,
            before: Snapshot {
                caddy: serde_json::from_value(caddy.clone())?,
                pools: vec![],
                dns: None,
                certificate_scopes: Vec::new(),
            },
            after: Snapshot {
                caddy: serde_json::from_value(caddy)?,
                pools: vec![],
                dns: None,
                certificate_scopes: Vec::new(),
            },
            previous_leaf: None,
            leaf: serde_json::from_value(leaf)?,
            root_certificate: self.root.pem().to_owned(),
            ssh: serde_json::from_value(ssh)?,
            probe_ssh: self.probe_ssh,
        };
        let payload = route_plan::build_clustered(
            &input,
            &Clustered {
                router: self.router,
                nodes,
                leaves,
            },
        )?;
        Ok(Some(serde_json::from_str(&serde_json::to_string(
            &payload,
        )?)?))
    }
}

#[derive(laravel::db::FromRow)]
struct Vpn {
    id: i64,
}

/// Add the same Route plan to the clone create envelope and its direct
/// provisioning input. The caller owns Route reservation and publication holds.
#[allow(
    dead_code,
    reason = "The Conn create admission composes its prepared intent"
)]
pub(crate) async fn attach_to_create(
    capture: Capture<'_>,
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    intent: &mut serde_json::Value,
) -> laravel::Result<()> {
    let invalid = || crate::engine::fail("engine.instance_plan_mismatch");
    if intent["route_id"].as_i64() != Some(route)
        || intent["instance_id"].as_i64() != Some(instance)
        || !intent["direct_provisioning"].is_object()
    {
        return Err(invalid());
    }
    let Some(publication) = capture.plan(tx, route, instance).await? else {
        return Ok(());
    };
    let fields = intent.as_object_mut().ok_or_else(invalid)?;
    if publication.keys().any(|key| fields.contains_key(key)) {
        return Err(invalid());
    }
    fields.extend(publication);
    intent["direct_provisioning"]["route"] = intent["route_create"].clone();
    Ok(())
}

#[derive(laravel::db::FromRow)]
struct StoredRoute {
    sites_published: bool,
    publication: String,
    node_id: Option<i64>,
    cluster_id: Option<i64>,
    transition_node_id: Option<i64>,
    transition_cluster_id: Option<i64>,
    replaces_route_id: Option<i64>,
    replaced_by_route_id: Option<i64>,
}

#[allow(dead_code, reason = "The Conn aliases consume all publication inputs")]
pub(crate) struct RouteRenders {
    pub(crate) previous: serde_json::Value,
    pub(crate) proposed: serde_json::Value,
    pub(crate) leaf: RouteLeaf,
}

#[allow(dead_code, reason = "The Conn aliases consume these catalog renders")]
pub(crate) async fn renders(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    config: Config<'_>,
    contributions: Contributions,
    certificate_node: &CertificateNode<'_>,
    root: &PublicRoot,
) -> laravel::Result<Option<RouteRenders>> {
    let invalid = || crate::route_engine::invalid("caddy.route_catalog_unavailable");
    let stored = tx
        .query(
            "select sites_published,publication,node_id,cluster_id,
        transition_node_id,transition_cluster_id,replaces_route_id,replaced_by_route_id
        from routes where id=? and kind='app'",
        )
        .bind(route)
        .select_one_as::<StoredRoute>()
        .await?
        .ok_or_else(invalid)?;
    if stored.sites_published {
        return Ok(None);
    }
    if stored.publication != "private"
        || stored.cluster_id.is_some()
        || stored.transition_node_id.is_some()
        || stored.transition_cluster_id.is_some()
        || stored.replaces_route_id.is_some()
        || stored.replaced_by_route_id.is_some()
    {
        return Err(crate::route_plan::unavailable());
    }
    let Some(node) = stored.node_id else {
        return Err(invalid());
    };
    let sole_target = tx
        .query(
            "select i.id from route_targets t join instances i on i.id=t.instance_id
        join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
        where t.route_id=? and i.node_id=? and r.clone_source_instance_id is not null
        and i.status in ('reserved','source_resolved')
        and (select count(*) from route_targets where route_id=t.route_id)=1",
        )
        .bind(route)
        .bind(node)
        .scalar::<i64>()
        .await?;
    if sole_target != Some(instance) {
        return Err(invalid());
    }
    let site = checkout::placed(tx, route, instance)
        .await?
        .filter(|site| site.node_id == node && node == certificate_node.id)
        .ok_or_else(invalid)?;
    let scope = site.leaf_scope().ok_or_else(invalid)?;
    let leaf = certificates::route_leaf(certificate_node, scope, &site.domain, root)?;
    let catalog =
        StoredCatalog::capture_with_contributions(tx, node, config, contributions).await?;
    let previous = catalog.render_stored()?;
    let mut sites = catalog.routes().to_vec();
    if let Some(previous) = sites
        .iter_mut()
        .find(|previous| previous.domain == site.domain)
    {
        *previous = site;
    } else {
        sites.push(site);
    }
    let proposed = catalog.render(&sites, &catalog.certificates)?;
    Ok(Some(RouteRenders {
        previous,
        proposed,
        leaf,
    }))
}

impl RouteRenders {
    /// Build the native Route payload from the captured container renders.
    /// Container publication adds no Node PHP pools or checkout ACLs.
    #[allow(
        dead_code,
        reason = "The Conn aliases compose the resulting Route payload"
    )]
    pub(crate) fn plan(
        self,
        route: i64,
        instance: i64,
        root: &PublicRoot,
        pools: Vec<(String, String)>,
        ssh: crate::route_plan::Ssh,
        probe_ssh: crate::route_plan::Ssh,
    ) -> laravel::Result<serde_json::Map<String, serde_json::Value>> {
        use crate::route_plan::{Input, Snapshot, build};

        let input = Input {
            route,
            instance,
            domain: self.leaf.domain.clone(),
            checkout: String::new(),
            relative_root: String::new(),
            application: String::new(),
            laravel: false,
            container: true,
            wake: false,
            serving_nodes: vec![self.leaf.placement.node_id],
            ingress: None,
            readonly_vpn: None,
            before: Snapshot {
                caddy: serde_json::from_value(self.previous)?,
                pools: pools.clone(),
                dns: None,
                certificate_scopes: Vec::new(),
            },
            after: Snapshot {
                caddy: serde_json::from_value(self.proposed)?,
                pools,
                dns: None,
                certificate_scopes: Vec::new(),
            },
            previous_leaf: None,
            leaf: self.leaf,
            root_certificate: root.pem().to_owned(),
            ssh,
            probe_ssh,
        };
        let payload = build(&input)?;
        Ok(serde_json::from_str(&serde_json::to_string(&payload)?)?)
    }
}
