use std::{
    fmt,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

use crate::route_engine::invalid;

pub(crate) const RESOLVER_UNAVAILABLE: &str = "private_dns.resolver_unavailable";

#[derive(Debug)]
pub(crate) struct ResolverUnavailable;

impl fmt::Display for ResolverUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(RESOLVER_UNAVAILABLE)
    }
}

impl std::error::Error for ResolverUnavailable {}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct DnsRecord {
    pub(super) host: String,
    pub(super) address: Ipv4Addr,
}

pub(super) async fn withdrawn(
    server: Ipv4Addr,
    control: &DnsRecord,
    records: &[DnsRecord],
) -> laravel::Result<()> {
    let (control, answers) = tokio::join!(
        answers_address(server, control),
        futures_util::future::join_all(
            records.iter().map(|record| answers_address(server, record))
        ),
    );
    verify(control, &answers)
}

fn verify(control: Option<bool>, answers: &[Option<bool>]) -> laravel::Result<()> {
    if control != Some(true) {
        return Err(ResolverUnavailable.into());
    }
    if answers.iter().any(|answer| *answer != Some(false)) {
        return Err(invalid("private_dns.withdrawal_unconfirmed"));
    }
    Ok(())
}

async fn answers_address(server: Ipv4Addr, record: &DnsRecord) -> Option<bool> {
    let mut id = [0; 2];
    getrandom::fill(&mut id).ok()?;
    let mut question = Vec::new();
    for label in record.host.split('.') {
        question.push(u8::try_from(label.len()).ok()?);
        question.extend_from_slice(label.as_bytes());
    }
    question.extend_from_slice(&[0, 0, 1, 0, 1]); // Root label, A, IN.
    let mut request = vec![id[0], id[1], 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    request.extend_from_slice(&question);
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).await?;
        socket.connect(SocketAddrV4::new(server, 53)).await?;
        socket.send(&request).await?;
        let mut bytes = vec![0; 4096];
        let length = socket.recv(&mut bytes).await?;
        bytes.truncate(length);
        Ok::<_, std::io::Error>(bytes)
    })
    .await
    .ok()?
    .ok()?;
    still_answers(&response, id, &question, record.address)
}

fn word(bytes: &[u8], index: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(index..index + 2)?.try_into().ok()?,
    ))
}

/// Verify the response and inspect its A answers. A public answer may still exist after the private record leaves.
fn still_answers(response: &[u8], id: [u8; 2], query: &[u8], retired: Ipv4Addr) -> Option<bool> {
    let flags = word(response, 2)?;
    let count = word(response, 6)?;
    let answers_valid = match flags & 15 {
        0 => true,
        3 => count == 0,
        // After the guarded reload, an uncatalogued name can be forwarded. The backend may
        // refuse recursion. The listener's own private answers are authoritative.
        5 => count == 0 && flags & 0x0400 == 0,
        _ => false,
    };
    if response.get(..2)? != id
        || flags & 0xFA00 != 0x8000 // Response, standard query, complete packet.
        || !answers_valid
        || word(response, 4)? != 1
        || response.get(12..12 + query.len())? != query
    {
        return None;
    }
    let mut offset = 12 + query.len();
    let mut found = false;
    for _ in 0..count {
        loop {
            let size = usize::from(*response.get(offset)?);
            offset += 1;
            match size {
                0 => break,
                1..=63 => offset += size,
                192..=255 => {
                    let pointer = ((size & 63) << 8) | usize::from(*response.get(offset)?);
                    if pointer >= offset - 1 {
                        return None;
                    }
                    offset += 1;
                    break;
                }
                _ => return None,
            }
        }
        let kind = word(response, offset)?;
        let class = word(response, offset + 2)?;
        let length = usize::from(word(response, offset + 8)?);
        offset += 10;
        let data = response.get(offset..offset + length)?;
        if kind == 1 && class == 1 {
            if length != 4 {
                return None;
            }
            found |= data == retired.octets();
        }
        offset += length;
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_valid_answer_without_the_retired_address_confirms_withdrawal() {
        let id = [1, 2];
        let query = b"\x05track\x04test\x00\x00\x01\x00\x01";
        let retired = Ipv4Addr::new(10, 45, 0, 2);
        let mut response = vec![1, 2, 0x81, 0x83, 0, 1, 0, 0, 0, 0, 0, 0];
        response.extend_from_slice(query);
        assert_eq!(still_answers(&response, id, query, retired), Some(false));

        response[3] = 0x80;
        response[7] = 1;
        response.extend_from_slice(&[0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 10, 45, 0, 2]);
        assert_eq!(still_answers(&response, id, query, retired), Some(true));
        assert_eq!(
            still_answers(&response, id, query, Ipv4Addr::LOCALHOST),
            Some(false)
        );
        assert_eq!(
            still_answers(&response[..response.len() - 1], id, query, retired),
            None
        );
        response[2] |= 0x02;
        assert_eq!(still_answers(&response, id, query, retired), None);
    }

    #[test]
    fn accepts_only_an_empty_forwarded_refusal() {
        let id = [1, 2];
        let query = b"\x05track\x04test\x00\x00\x01\x00\x01";
        let retired = Ipv4Addr::new(10, 45, 0, 2);
        let mut response = vec![1, 2, 0x81, 0x85, 0, 1, 0, 0, 0, 0, 0, 0];
        response.extend_from_slice(query);
        assert_eq!(still_answers(&response, id, query, retired), Some(false));

        response[2] |= 0x04;
        assert_eq!(still_answers(&response, id, query, retired), None);
        response[2] &= !0x04;
        response[7] = 1;
        assert_eq!(still_answers(&response, id, query, retired), None);
    }

    #[test]
    fn requires_a_positive_control_and_absent_withdrawn_answers() {
        assert!(verify(Some(true), &[Some(false)]).is_ok());
        for control in [Some(false), None] {
            let error = verify(control, &[Some(false)]).unwrap_err();
            assert!(error.chain().any(|cause| cause.is::<ResolverUnavailable>()));
        }
        assert!(verify(Some(true), &[Some(true)]).is_err());
        assert!(verify(Some(true), &[None]).is_err());
    }
}
