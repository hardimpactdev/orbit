//! Placement of an app Route's workload, Router and Ingress sites.
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Workload {
    pub instance: i64,
    pub node: i64,
}

#[derive(Clone, Copy)]
pub struct Router {
    pub node: i64,
    pub wireguard: Option<Ipv4Addr>,
}

pub struct AppRoute<'a> {
    /// Eligible workloads in stored target order.
    pub targets: &'a [Workload],
    pub router: Option<Router>,
    /// Serving Ingress when the public edge is live.
    pub ingress: Option<i64>,
    pub workload_certificate_staged: bool,
    pub router_certificate_staged: bool,
    pub authoritative: bool,
    pub has_live_removal: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Site {
    Workload {
        target: Workload,
        public: bool,
    },
    Pool {
        node: i64,
        local: Vec<Workload>,
        remote: Vec<Workload>,
    },
    Router {
        node: i64,
        targets: Vec<Workload>,
        public: bool,
        public_upstream: bool,
    },
    Unavailable {
        node: i64,
    },
    Ingress {
        node: i64,
    },
}

impl Site {
    pub fn node(&self) -> i64 {
        match self {
            Self::Workload { target, .. } => target.node,
            Self::Pool { node, .. }
            | Self::Router { node, .. }
            | Self::Unavailable { node }
            | Self::Ingress { node } => *node,
        }
    }
}

/// Project a Route with the given Router. For ordinary Routes, the caller sets
/// both certificate gates. For a pending replacement, the stored step owns each gate.
pub fn project(route: &AppRoute<'_>) -> Vec<Site> {
    if !route.workload_certificate_staged {
        return Vec::new();
    }
    let router = route.router.filter(|_| route.router_certificate_staged);
    let router_node = router.map(|router| router.node);
    let shared_edge = route.ingress.is_some() && route.ingress == router_node;
    let edge_has_workload = route
        .targets
        .iter()
        .any(|target| Some(target.node) == route.ingress);
    let (local, remote): (Vec<_>, Vec<_>) = route
        .targets
        .iter()
        .copied()
        .partition(|target| Some(target.node) == router_node);
    let proxy =
        router.filter(|router| router.wireguard.is_some() && !shared_edge && !remote.is_empty());
    let pool = proxy.is_some() && !local.is_empty();
    let mut sites: Vec<_> = route
        .targets
        .iter()
        .copied()
        .filter_map(|target| {
            let public = Some(target.node) == route.ingress;
            (public || !pool || Some(target.node) != router_node)
                .then_some(Site::Workload { target, public })
        })
        .collect();
    if let Some(proxy) = proxy {
        sites.push(if pool {
            Site::Pool {
                node: proxy.node,
                local,
                remote,
            }
        } else {
            Site::Router {
                node: proxy.node,
                targets: remote,
                public: false,
                public_upstream: edge_has_workload,
            }
        });
    }
    if let Some(router) = router
        && route.targets.is_empty()
        && route.authoritative
        && !route.has_live_removal
    {
        sites.push(Site::Unavailable { node: router.node });
    }
    if let Some(node) = route.ingress.filter(|_| !edge_has_workload) {
        sites.push(if shared_edge {
            Site::Router {
                node,
                targets: route.targets.to_vec(),
                public: true,
                public_upstream: false,
            }
        } else {
            Site::Ingress { node }
        });
    }
    sites
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_pool_is_replaced_by_the_ingress_site_on_the_shared_edge() {
        let local = Workload {
            instance: 1,
            node: 9,
        };
        let remote = Workload {
            instance: 2,
            node: 12,
        };
        let mut route = AppRoute {
            targets: &[local, remote],
            router: Some(Router {
                node: 9,
                wireguard: Some(Ipv4Addr::LOCALHOST),
            }),
            ingress: Some(20),
            workload_certificate_staged: true,
            router_certificate_staged: true,
            authoritative: true,
            has_live_removal: false,
        };
        assert_eq!(
            project(&route),
            [
                Site::Workload {
                    target: remote,
                    public: false
                },
                Site::Pool {
                    node: 9,
                    local: vec![local],
                    remote: vec![remote]
                },
                Site::Ingress { node: 20 },
            ]
        );
        route.ingress = Some(9);
        assert_eq!(
            project(&route),
            [
                Site::Workload {
                    target: local,
                    public: true
                },
                Site::Workload {
                    target: remote,
                    public: false
                },
            ]
        );
        route.ingress = None;
        route.router_certificate_staged = false;
        assert_eq!(
            project(&route),
            [
                Site::Workload {
                    target: local,
                    public: false
                },
                Site::Workload {
                    target: remote,
                    public: false
                },
            ]
        );
        route.workload_certificate_staged = false;
        assert!(project(&route).is_empty());
    }
}
