//! Read-only MessageBox host advertisements from a caller-selected lookup.
use crate::{exact, invalid, key, Error};
use bsv::{
    primitives::public_key::PublicKey,
    script::{
        locking_script::LockingScript, op::Op, script::Script, script_chunk::ScriptChunk,
        templates::push_drop,
    },
    services::{
        overlay_tools::{LookupAnswer, LookupOutputEntry, LookupQuestion, LookupResolver},
        ServicesError,
    },
    transaction::beef::Beef,
    wallet::{
        proto_wallet::ProtoWallet,
        types::{Counterparty, CounterpartyType, Protocol},
    },
};
use serde_json::json;
use std::future::Future;
use url::{Host, Url};

const MAX_OUTPUTS: usize = 256;
const MAX_BEEF_BYTES: usize = 32 * 1024 * 1024;
const MAX_HOST_BYTES: usize = 2048;

/// An advertisement with a valid signature from the requested identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHostAdvertisement {
    pub host: String,
    pub transaction_id: String,
    pub output_index: u32,
}

/// An identity-wide discovery result, associated with the caller's local box context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDiscovery {
    pub recipient: String,
    pub message_box: String,
    pub signed_advertisements: Vec<SignedHostAdvertisement>,
    pub malformed_outputs: usize,
    pub unverified_signatures: usize,
}

impl<T: crate::transport::Transport> crate::Client<T> {
    /// Read signed candidates through the caller's SDK resolver. The configured
    /// MessageBox origin stays pinned for every subsequent operation.
    pub async fn query_advertisements(
        &self,
        recipient: &str,
        message_box: &str,
        resolver: &LookupResolver,
    ) -> Result<HostDiscovery, Error> {
        lookup_advertised_hosts(recipient, message_box, |question| async move {
            resolver.query(&question, None).await
        })
        .await
    }
}

/// Ask an injected Overlay lookup for MessageBox advertisements. The lookup
/// service indexes identity keys. `message_box` is local context and the
/// advertisement signature covers the identity and host only. The result does
/// not establish current chain state or host authentication, or select a host.
pub async fn lookup_advertised_hosts<F, Fut>(
    recipient: &str,
    message_box: &str,
    lookup: F,
) -> Result<HostDiscovery, Error>
where
    F: FnOnce(LookupQuestion) -> Fut,
    Fut: Future<Output = Result<LookupAnswer, ServicesError>>,
{
    exact(message_box, 128)?;
    key(recipient)?;
    let public_key =
        PublicKey::from_string(recipient).map_err(|_| invalid("invalid recipient identity"))?;
    if public_key.to_der_hex() != recipient {
        return Err(invalid("expected canonical lowercase recipient identity"));
    }
    let question = LookupQuestion {
        service: "ls_messagebox".into(),
        query: json!({"identityKey": recipient}),
    };
    let LookupAnswer::OutputList { outputs } = lookup(question)
        .await
        .map_err(|error| Error::HostLookup(error.to_string()))?
    else {
        return Err(Error::Protocol(
            "host lookup must return an output list".into(),
        ));
    };
    if outputs.len() > MAX_OUTPUTS
        || outputs
            .iter()
            .try_fold(0_usize, |size, entry| size.checked_add(entry.beef.len()))
            .is_none_or(|size| size > MAX_BEEF_BYTES)
    {
        return Err(Error::Protocol(
            "host lookup exceeds the advertisement limits".into(),
        ));
    }

    let wallet = ProtoWallet::anyone();
    let protocol = Protocol {
        security_level: 1,
        protocol: "messagebox advertisement".into(),
    };
    let identity = public_key.to_der();
    let counterparty = Counterparty {
        counterparty_type: CounterpartyType::Other,
        public_key: Some(public_key),
    };
    let mut result = HostDiscovery {
        recipient: recipient.to_owned(),
        message_box: message_box.to_owned(),
        signed_advertisements: Vec::new(),
        malformed_outputs: 0,
        unverified_signatures: 0,
    };
    for entry in outputs {
        let Some(decoded) = decode_advertisement(&entry, &identity) else {
            result.malformed_outputs += 1;
            continue;
        };
        if wallet
            .verify_signature_sync(
                Some(&decoded.payload),
                None,
                &decoded.signature,
                &protocol,
                "1",
                &counterparty,
                false,
            )
            .unwrap_or(false)
        {
            result.signed_advertisements.push(SignedHostAdvertisement {
                host: decoded.host,
                transaction_id: decoded.transaction_id,
                output_index: entry.output_index,
            });
        } else {
            result.unverified_signatures += 1;
        }
    }
    Ok(result)
}

struct DecodedAdvertisement {
    host: String,
    transaction_id: String,
    payload: Vec<u8>,
    signature: Vec<u8>,
}

fn decode_advertisement(
    entry: &LookupOutputEntry,
    identity: &[u8],
) -> Option<DecodedAdvertisement> {
    let beef = Beef::from_binary_strict(&entry.beef).ok()?;
    let transaction = match beef.atomic_txid.as_deref() {
        Some(txid) => beef.find_txid(txid)?,
        None => beef.txs.last()?,
    }
    .tx
    .as_ref()?;
    let output = transaction.outputs.get(entry.output_index as usize)?;
    let decoded = push_drop::decode(&output.locking_script).ok()?;
    let [key, host_bytes, signature] = decoded.fields.as_slice() else {
        return None;
    };
    if key != identity || host_bytes.len() > MAX_HOST_BYTES || !(8..=80).contains(&signature.len())
    {
        return None;
    }
    let host = normalize_advertised_host(std::str::from_utf8(host_bytes).ok()?)?;
    // The SDK decoder accepts noncanonical spends. Compare the original script
    // to the bounded canonical envelope used by the TS MessageBox client.
    let canonical = LockingScript::from_script(Script::from_chunks(vec![
        data_push(&decoded.locking_public_key.to_der()),
        ScriptChunk::new_opcode(Op::OpCheckSig),
        data_push(key),
        data_push(host_bytes),
        data_push(signature),
        ScriptChunk::new_opcode(Op::Op2Drop),
        ScriptChunk::new_opcode(Op::OpDrop),
    ]));
    if !output.locking_script.bytes_eq(&canonical) {
        return None;
    }
    Some(DecodedAdvertisement {
        host,
        transaction_id: transaction.id().ok()?,
        payload: [identity, host_bytes].concat(),
        signature: signature.clone(),
    })
}

// All fields passed here are longer than one byte and bounded to 2048 bytes.
fn data_push(bytes: &[u8]) -> ScriptChunk {
    let opcode = match bytes.len() {
        len @ 2..=75 => len as u8,
        76..=255 => Op::OpPushData1.to_byte(),
        _ => Op::OpPushData2.to_byte(),
    };
    ScriptChunk::new_raw(opcode, Some(bytes.to_vec()))
}

fn normalize_advertised_host(text: &str) -> Option<String> {
    exact(text, MAX_HOST_BYTES).ok()?;
    let url = Url::parse(text).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || is_local_host(url.host()?)
    {
        return None;
    }
    Some(format!(
        "{}{}",
        url.origin().ascii_serialization(),
        url.path().trim_end_matches('/')
    ))
}

fn is_local_host(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.');
            matches!(domain, "localhost" | "example.com")
                || [
                    ".localhost",
                    ".local",
                    ".lan",
                    ".home",
                    ".internal",
                    ".test",
                    ".invalid",
                    ".example.com",
                ]
                .iter()
                .any(|suffix| domain.ends_with(suffix))
        }
        Host::Ipv4(address) => matches!(
            address.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        Host::Ipv6(address) => {
            let [network, subnet, ..] = address.segments();
            address.is_unspecified()
                || address.is_loopback()
                || address.is_unique_local()
                || address.is_unicast_link_local()
                || address.is_multicast()
                || address.to_ipv4_mapped().is_some()
                || (network, subnet) == (0x2001, 0xdb8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn parses_the_existing_ts_advertisement_shape() {
        let fixture: Value =
            serde_json::from_str(include_str!("../interop/fixtures/host-discovery-v1.json"))
                .unwrap();
        let outputs = &fixture["answer"]["outputs"];
        let entry: LookupOutputEntry = serde_json::from_value(outputs[0].clone()).unwrap();
        let identity = PublicKey::from_string(fixture["recipient"].as_str().unwrap())
            .unwrap()
            .to_der();
        let decoded = decode_advertisement(&entry, &identity).unwrap();
        assert_eq!(decoded.host, fixture["advertisedHost"]);
        assert_eq!(decoded.transaction_id, fixture["txid"]);
        assert_eq!(
            decoded.payload,
            [identity.as_slice(), decoded.host.as_bytes()].concat()
        );
    }
    #[test]
    fn advertised_hosts_keep_the_https_path_and_reject_local_targets() {
        assert_eq!(
            normalize_advertised_host("https://messages.example.org/api///").as_deref(),
            Some("https://messages.example.org/api")
        );
        for url in [
            "https://localhost",
            "https://127.0.0.1",
            "https://[::ffff:127.0.0.1]",
            "https://messages.example.org?query=1",
            "http://messages.example.org",
        ] {
            assert!(normalize_advertised_host(url).is_none(), "{url}");
        }
    }
}
