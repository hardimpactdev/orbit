//! Fresh PostgreSQL login attestation with SCRAM required on the wire.

use std::{
    io,
    path::Path,
    pin::Pin,
    task::{Context, Poll},
};

use orbit_executor_core::order::VerifiedOrder;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

use crate::database_run::{self, Login, Run, Target};
use crate::postgres_create::stale;
use crate::postgres_managed::{check_login, connect_stream, query_failed, validate_names, within};
use crate::postgres_removal::validate_role;
use crate::Failure;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    run: Target,
    database: String,
    schema: String,
    role: String,
    database_oid: u32,
    owner_oid: u32,
    schema_oid: u32,
    role_oid: u32,
    epoch: i64,
    #[serde(rename = "sealed")]
    _sealed: String,
}

// The first server frame must be AuthenticationSASL. Feed its prefix back to the
// PostgreSQL client, which performs the exchange and verifies the server proof.
struct ScramRequired<T> {
    stream: T,
    prefix: [u8; 9],
    received: usize,
    delivered: usize,
}

impl<T> ScramRequired<T> {
    fn new(stream: T) -> Self {
        Self {
            stream,
            prefix: [0; 9],
            received: 0,
            delivered: 0,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for ScramRequired<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while this.received < this.prefix.len() {
            let mut input = ReadBuf::new(&mut this.prefix[this.received..]);
            std::task::ready!(Pin::new(&mut this.stream).poll_read(cx, &mut input))?;
            if input.filled().is_empty() {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            this.received += input.filled().len();
        }
        if this.prefix[0] != b'R' || this.prefix[5..] != 10_u32.to_be_bytes() {
            return Poll::Ready(Err(io::Error::other(
                "PostgreSQL SASL authentication required",
            )));
        }
        if this.delivered < this.prefix.len() {
            let end = this.prefix.len().min(this.delivered + output.remaining());
            output.put_slice(&this.prefix[this.delivered..end]);
            this.delivered = end;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.stream).poll_read(cx, output)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for ScramRequired<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Attests a fresh SCRAM login and the expected owner or reader privileges on one database.
///
/// # Errors
///
/// The connection, SCRAM exchange, identity or privilege facts could not be verified.
pub fn postgres_login_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: Input = database_run::input(order)?;
    validate_role(&input.run, &input.role)?;
    validate_names(&[&input.database, &input.schema])?;
    let login: Login = database_run::secret(order, key)?;
    database_run::validate_password(&login.password)?;
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let stream = run.connect_service()?;
        stream.set_nonblocking(true).map_err(|_| query_failed())?;
        let stream = TcpStream::from_std(stream).map_err(|_| query_failed())?;
        let client = connect_stream(
            ScramRequired::new(stream),
            &input.database,
            &input.role,
            &login.password,
        )
        .await?;
        check_login(&client, &input.database, &input.role).await?;
        let verified: bool = client.query_one(
            "SELECT EXISTS (
                 SELECT FROM pg_catalog.pg_database d, pg_catalog.pg_namespace n, pg_catalog.pg_roles r
                 WHERE d.datname=current_database() AND d.oid=$1 AND d.datdba=$2
                   AND n.nspname=$3 AND n.oid=$4 AND r.rolname=current_user AND r.oid=$5
                   AND r.rolcanlogin AND NOT (r.rolreplication OR r.rolsuper OR r.rolcreatedb OR r.rolcreaterole OR r.rolbypassrls)
                   AND (extract(epoch FROM pg_postmaster_start_time()) * 1000000)::bigint=$6
                   AND has_database_privilege(d.oid,'CONNECT') AND has_schema_privilege(n.oid,'USAGE')
                   AND CASE WHEN r.oid=d.datdba THEN
                       has_database_privilege(d.oid,'CREATE') AND has_schema_privilege(n.oid,'CREATE')
                   ELSE
                       NOT has_database_privilege(d.oid,'CREATE') AND NOT has_schema_privilege(n.oid,'CREATE')
                       AND EXISTS (SELECT FROM pg_catalog.pg_default_acl a, LATERAL pg_catalog.aclexplode(a.defaclacl) x
                                   WHERE a.defaclrole=$2 AND a.defaclnamespace=n.oid AND a.defaclobjtype='r'
                                     AND x.grantee=r.oid AND x.grantor=$2 AND x.privilege_type='SELECT' AND NOT x.is_grantable)
                   END)",
            &[&input.database_oid, &input.owner_oid, &input.schema, &input.schema_oid, &input.role_oid, &input.epoch],
        ).await.map_err(|_| query_failed())?.get(0);
        if !verified {
            return Err(stale());
        }
        run.check()?;
        Ok(
            json!({"database_oid":input.database_oid, "role_oid":input.role_oid, "epoch":input.epoch, "authenticated":true}),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    #[test]
    fn only_a_sasl_challenge_reaches_the_client() {
        within(
            std::time::Instant::now() + std::time::Duration::from_secs(2),
            async {
                for mode in [0_u32, 3, 5, 10] {
                    let mut packet = vec![b'R', 0, 0, 0, 8];
                    packet.extend_from_slice(&mode.to_be_bytes());
                    let mut stream = ScramRequired::new(packet.as_slice());
                    let mut bytes = Vec::new();
                    let result = stream.read_to_end(&mut bytes).await;
                    assert_eq!(result.is_ok(), mode == 10);
                    if mode == 10 {
                        assert_eq!(bytes, packet);
                    } else {
                        assert_eq!(bytes.len(), 0);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
    }
}
