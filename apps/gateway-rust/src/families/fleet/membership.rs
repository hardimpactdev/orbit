//! The shared eligible member set and order for CLI convergence and Fleet rollout.
use laravel::db::AnyTransaction;

#[derive(Debug, PartialEq, Eq, laravel::db::FromRow)]
pub(super) struct Member {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) user: String,
    pub(super) architecture: Option<String>,
    pub(super) cli_required: i64,
    group: i64,
}

pub(super) async fn rollout_members(
    tx: &mut AnyTransaction<'_>,
    serving_host: Option<i64>,
    pinned_order: &[&str],
) -> laravel::Result<Vec<Member>> {
    let mut members = tx
        .query(
            "select n.id, n.name, n.user, n.architecture,
                exists (select 1 from node_roles r where r.node_id = n.id
                    and r.role = 'ci-runner' and r.status != 'removing') as cli_required,
                max(case r.role
                    when 'app-dev' then 1
                    when 'ci-runner' then 2 when 'metrics' then 2
                    when 'analytics' then 2 when 's3' then 2
                    when 'app-prod' then 4 when 'ingress' then 4 when 'swamp' then 4
                    else 3 end) as \"group\"
             from nodes n
             join node_roles r on r.node_id = n.id and r.status = 'active'
                 and r.role not in ('agent', 'gateway')
             where n.status = 'active' and n.platform = 'linux'
                 and coalesce(n.wireguard_ip, '') != ''
                 and coalesce(n.ssh_host_fingerprint, '') != ''
                 and n.id != coalesce(?, 0)
                 and not exists (select 1 from node_roles gateway where gateway.node_id = n.id
                     and gateway.role = 'gateway')
             group by n.id",
        )
        .bind(serving_host)
        .select_as::<Member>()
        .await?;
    order_members(&mut members, pinned_order);
    Ok(members)
}

fn order_members(members: &mut [Member], pinned: &[&str]) {
    let pinned: std::collections::HashMap<&str, usize> = pinned
        .iter()
        .copied()
        .enumerate()
        .map(|(index, name)| (name, index))
        .collect();
    members.sort_by_key(|member| {
        let rank = pinned
            .get(member.name.as_str())
            .copied()
            .unwrap_or(usize::MAX);
        (rank, member.group, member.id)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    #[tokio::test]
    async fn filters_by_management_and_workload_then_orders_by_latest_group() {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))
            .unwrap();
        let mut tx = db.begin().await.unwrap();
        tx.query(
            "create table nodes (id integer primary key, name text, user text, architecture text,
                  status text, platform text, wireguard_ip text, ssh_host_fingerprint text)",
        )
        .statement()
        .await
        .unwrap();
        tx.query("create table node_roles (node_id integer, role text, status text)")
            .statement()
            .await
            .unwrap();
        tx.query(
            "insert into nodes values
            (1, 'main', 'orbit', 'x86_64', 'active', 'linux', '10.0.0.1', 'pin'),
            (2, 'developer', 'orbit', 'x86_64', 'active', 'linux', '10.0.0.2', 'pin'),
            (3, 'mixed', 'orbit', 'aarch64', 'active', 'linux', '10.0.0.3', 'pin'),
            (4, 'agent-only', 'orbit', 'x86_64', 'active', 'linux', '10.0.0.4', 'pin'),
            (5, 'unpinned', 'orbit', 'x86_64', 'active', 'linux', '10.0.0.5', ''),
            (6, 'workload', 'orbit', 'x86_64', 'active', 'linux', '10.0.0.6', 'pin'),
            (7, 'old', 'orbit', 'x86_64', 'active', 'linux', '10.0.0.7', 'pin')",
        )
        .statement()
        .await
        .unwrap();
        tx.query(
            "insert into node_roles values
            (1, 'app-dev', 'active'), (2, 'app-dev', 'active'),
            (3, 'ci-runner', 'active'), (3, 'swamp', 'active'),
            (4, 'agent', 'active'), (5, 'app-dev', 'active'),
            (6, 'database', 'active'), (7, 'gateway', 'removing'), (7, 'swamp', 'active')",
        )
        .statement()
        .await
        .unwrap();

        let members = rollout_members(&mut tx, Some(1), &[]).await.unwrap();
        assert_eq!(
            members.iter().map(|member| member.id).collect::<Vec<_>>(),
            [2, 6, 3]
        );
        assert_eq!(members.last().unwrap().cli_required, 1);
        let pinned = rollout_members(&mut tx, Some(1), &["agent-only", "mixed"])
            .await
            .unwrap();
        assert_eq!(
            pinned.iter().map(|member| member.id).collect::<Vec<_>>(),
            [3, 2, 6]
        );
    }
}
