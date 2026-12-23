# Alternative node addresses

Use the relay to find a peer by its Golem `NodeId` before opening a peer
connection. The application chooses which transport to try. The existing
`forward_reliable`, `forward_transfer` and `forward_unreliable` paths keep their
current behavior. Neither the relay server nor the client library starts Iroh.

## Publishing and looking up an Iroh endpoint

Use `ya_relay_client::model::IROH_TICKET_V1` (`iroh-ticket.v1`) for the binary
[`EndpointTicket`](https://docs.rs/iroh-tickets/latest/src/iroh_tickets/endpoint.rs.html).
It carries the endpoint ID together with the relay URL and direct addresses
that the publisher chooses to include. A usable path lets the caller try
Iroh immediately. The application handles the Iroh types and serialization.
The relay client signs and transports the bytes without an Iroh dependency.

The following application code uses `iroh-base` and `iroh-tickets` 1.x.
Pass a filtered address with only the paths you intend to publish. The relay
and any connected client that knows a node ID or alias can read the record.

```rust
use iroh_base::EndpointAddr;
use iroh_tickets::{endpoint::EndpointTicket, Ticket};
use ya_relay_client::{Client, model::{NodeId, IROH_TICKET_V1}};

async fn publish(client: &Client, public_addr: EndpointAddr) -> anyhow::Result<bool> {
    let bytes = EndpointTicket::new(public_addr).encode_bytes();
    client.set_alternative_address(IROH_TICKET_V1, bytes).await
}

async fn lookup(client: &Client, peer: NodeId) -> anyhow::Result<Option<EndpointAddr>> {
    let Some(bytes) = client.find_alternative_address(peer, IROH_TICKET_V1).await? else {
        return Ok(None);
    };
    Ok(Some(EndpointTicket::decode_bytes(&bytes)?.into()))
}
```

Follow [`endpoint.watch_addr()`](https://docs.rs/iroh/latest/iroh/endpoint/struct.Endpoint.html#method.watch_addr)
in the application. Publish again when the filtered addresses change. To
withdraw only the Iroh ticket, call
`client.remove_alternative_address(IROH_TICKET_V1).await?`.

The separate `iroh` entry carries just the 32-byte endpoint ID. An ID-only
connection needs [Iroh address lookup](https://docs.rs/iroh/latest/iroh/struct.EndpointAddr.html)
or previously known paths. Both peers must agree on an
[ALPN](https://docs.rs/iroh/latest/iroh/endpoint/struct.Endpoint.html#method.connect).
Set a timeout for dialing and authenticate the expected Golem identity on
the new connection before exchanging application data. If discovery returns
no supported address or the connection fails, the application can use the
existing relay client. Discard invalid records and never dial an unverified hint.

## Updates and compatibility

- `set_alternative_address(network, bytes)` replaces the entries for one
  network at the position of its first entry, or appends a new network.
  `remove_alternative_address(network)` removes that network's entries.
  Client clones share the list and serialize updates to avoid lost changes.
- `set_alternative_addresses(entries)` replaces the entire ordered list.
  Pass `vec![]` to withdraw all addresses. An entry contains a network
  name matching `[a-z][a-z0-9.-]{0,31}` and nonempty transport-specific bytes.
  Ignore unknown networks. All networks share the limits below.
- `local_alternative_addresses()` reads the last signed list without a network
  request. It can include an update that the relay has yet to acknowledge.
  `find_alternative_addresses(peer)` fetches the verified list from the relay.
  `find_alternative_address(peer, network)` returns the first matching payload
  or `None`. Use the list method when looking for multiple networks at once.
- A successful publication returns `true`. A legacy relay ignores the new
  field and returns no revision, so the client returns `false`. A missing
  record on an existing node gives an empty list. A failed request, unknown
  node, invalid signature or missing identity proof gives an error.
- The client keeps the latest signed list across network errors and registers
  it again when it reconnects to the relay.
- `Request.Register` field 2 carries a signed record. An absent field leaves
  an existing record intact. `Response.Register` field 2 acknowledges the
  revision. Setting field 3 of `Request.Node` asks for the signed record
  (field 9 of `Response.Node`) and just the proofs needed to verify it.
  Regular node, slot and neighbourhood lookups keep their existing behavior.
  Alternative addresses never enter the UDP endpoint list or IP checker.

## Restoring sessions

When the relay saves its state, `sessions_v3.state` includes the signed
address record for each session that published one. A signed empty list
preserves the withdrawal revision. On startup the relay verifies each
record against the session key and the default identity before it exposes
the session for discovery. If a record fails verification, the relay skips
that session so the client can reconnect and register again.

The relay reads `sessions_v2.state` when the v3 file is absent, then
`sessions.state` if both newer files are absent. These older snapshots
contain no alternative addresses. After upgrading from one of them, a
client must reconnect or publish once to restore its addresses. Subsequent
v3 restores retain them without a new registration.

## Size limits

The publisher, relay and reader enforce the same limits per session. The
constants are available in `ya_relay_client::model`.

| Limit | Maximum | What counts |
|---|---:|---|
| `MAX_ADDRESSES` | 8 | Entries across all networks, including repeated network names |
| `MAX_ADDRESS_BYTES` | 256 bytes | One binary address or ticket |
| `MAX_ENTRIES_BYTES` | 512 bytes | Complete protobuf list, including network names, field tags and lengths |

If a ticket exceeds the limit, select fewer public paths and encode it again.
An invalid update leaves the last valid record in place. The relay never
truncates a signed record.

The outer packet carries `AlternativeAddresses` as a byte string. Before
decoding the repeated entries, the relay and reader reject records over 590
bytes. This budget includes the entry messages, their tags and lengths, the
revision and the signature. The relay sends only the default identity and,
for an alias lookup, the requested alias with their session key proofs.
Other aliases and UDP endpoint metadata do not increase the reply size.

## Signature and ordering

The default Golem identity signs the SHA-256 digest of the following bytes
using the same 65-byte signature representation as the relay handshake.

1. The ASCII string `ya-relay/alternative-addresses/v1` and a zero byte.
2. The 64-byte session public key and a positive big-endian `u64` revision.
3. For each entry, a `u8` network length, network bytes, a big-endian `u16`
   address length and address bytes.

The server checks the source socket, session and signature. Within a live
session it accepts identical retries and rejects stale or conflicting updates,
including updates that precede a withdrawal. The reader verifies the signature
and checks that the requested identity has proved ownership of the same session
key. Signatures do not guarantee freshness. A relay can omit or replay a
previously signed record, and the publisher can advertise an unreachable ID.
