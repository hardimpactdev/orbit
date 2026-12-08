//! The Fleet Root CA (`fleet_ca`, one row) and each node's intermediate CA (`node_pki`). Both keys are encrypted with
//! `APP_KEY`. See [`crate::pki`].

use chrono::{DateTime, Utc};

use super::{Encrypted, Result, sql, time, ts};

/// The stored Fleet Root CA.
pub struct Root {
    pub certificate: String,
    pub key: Encrypted<String>,
    /// `generated` or `imported`.
    pub source: String,
}

pub async fn root() -> Result<Option<Root>> {
    sql("SELECT certificate, private_key, source FROM fleet_ca WHERE id = 1")?
        .select_one()
        .await?
        .map(|r| {
            Ok(Root {
                certificate: r.try_get(0)?,
                key: r.try_get::<Encrypted<String>>(1)?,
                source: r.try_get(2)?,
            })
        })
        .transpose()
}

/// Stores the root. Without `replace`, a stored root stays. A replaced root leaves every node intermediate signed by the
/// old one; each is reissued at its node's next converge.
pub async fn put_root(
    certificate: &str,
    key: Encrypted<String>,
    source: &str,
    replace: bool,
) -> Result<()> {
    let query = if replace {
        "INSERT INTO fleet_ca (id, certificate, private_key, source, created_at) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET certificate = excluded.certificate, private_key = excluded.private_key,
            source = excluded.source, created_at = excluded.created_at"
    } else {
        "INSERT INTO fleet_ca (id, certificate, private_key, source, created_at) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO NOTHING"
    };
    sql(query)?
        .bind(certificate)
        .bind(&key)
        .bind(source)
        .bind(ts(Utc::now()))
        .statement()
        .await?;
    Ok(())
}

/// A node's intermediate CA.
pub struct Intermediate {
    pub node: String,
    pub certificate: String,
    pub key: Encrypted<String>,
    /// SHA-256 of the DER of the root that signed it.
    pub root_sha256: String,
    /// The private domain its name constraint permits.
    pub domain: String,
    pub not_after: DateTime<Utc>,
}

pub async fn intermediate(node: &str) -> Result<Option<Intermediate>> {
    sql("SELECT node, certificate, private_key, root_sha256, domain, not_after FROM node_pki WHERE node = ?1")?
        .bind(node)
        .select_one()
        .await?
        .map(|r| {
            Ok(Intermediate {
                node: r.try_get(0)?,
                certificate: r.try_get(1)?,
                key: r.try_get::<Encrypted<String>>(2)?,
                root_sha256: r.try_get(3)?,
                domain: r.try_get(4)?,
                not_after: time(&r, 5)?,
            })
        })
        .transpose()
}

pub async fn put_intermediate(i: &Intermediate) -> Result<()> {
    sql("INSERT INTO node_pki (node, certificate, private_key, root_sha256, domain, not_after, issued_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (node) DO UPDATE SET certificate = excluded.certificate, private_key = excluded.private_key,
            root_sha256 = excluded.root_sha256, domain = excluded.domain, not_after = excluded.not_after,
            issued_at = excluded.issued_at")?
    .bind(&i.node)
    .bind(&i.certificate)
    .bind(&i.key)
    .bind(&i.root_sha256)
    .bind(&i.domain)
    .bind(ts(i.not_after))
    .bind(ts(Utc::now()))
    .statement()
    .await?;
    Ok(())
}
