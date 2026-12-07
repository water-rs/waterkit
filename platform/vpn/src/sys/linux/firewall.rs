//! Blocking traffic outside the tunnel with an nftables table.

use std::borrow::Cow;

use nftables::batch::Batch;
use nftables::expr::{Expression, Meta, MetaKey, NamedExpression, Payload, PayloadField, Prefix};
use nftables::schema::{Chain, NfListObject, Rule, Table};
use nftables::stmt::{Match, Operator, Statement};
use nftables::types::{NfChainPolicy, NfChainType, NfFamily, NfHook};

use super::TUNNEL_BYPASS_MARK;
use crate::TunnelError;

/// The table the kill switch lives in.
const TABLE: &str = "waterkit_vpn";

/// Private and link-local networks `allow_lan` keeps reachable
/// (RFC 1918, RFC 3927, RFC 4193, RFC 4291).
const LAN_V4: &[(&str, u32)] = &[
    ("10.0.0.0", 8),
    ("172.16.0.0", 12),
    ("192.168.0.0", 16),
    ("169.254.0.0", 16),
];
const LAN_V6: &[(&str, u32)] = &[("fe80::", 10), ("fc00::", 7)];

fn nft_error(error: impl std::fmt::Display) -> TunnelError {
    TunnelError::Platform(format!("nftables (the `nft` tool) failed: {error}"))
}

fn accept_if(left: Expression<'static>, right: Expression<'static>) -> Statement<'static> {
    Statement::Match(Match {
        left,
        right,
        op: Operator::EQ,
    })
}

fn rule(statements: Vec<Statement<'static>>) -> NfListObject<'static> {
    NfListObject::Rule(Rule {
        family: NfFamily::INet,
        table: Cow::Borrowed(TABLE),
        chain: Cow::Borrowed("output"),
        expr: Cow::Owned(statements),
        handle: None,
        index: None,
        comment: None,
    })
}

/// Installs the table: outgoing traffic is dropped unless it leaves through
/// loopback or `device`, carries the bypass mark, or, with `allow_lan`,
/// goes to the local network.
pub(crate) fn block(device: &str, allow_lan: bool) -> Result<(), TunnelError> {
    let mut batch = Batch::new();
    let table = NfListObject::Table(Table {
        family: NfFamily::INet,
        name: Cow::Borrowed(TABLE),
        handle: None,
    });
    batch.add(table.clone());
    batch.delete(table);
    batch.add(NfListObject::Table(Table {
        family: NfFamily::INet,
        name: Cow::Borrowed(TABLE),
        handle: None,
    }));
    batch.add(NfListObject::Chain(Chain {
        family: NfFamily::INet,
        table: Cow::Borrowed(TABLE),
        name: Cow::Borrowed("output"),
        _type: Some(NfChainType::Filter),
        hook: Some(NfHook::Output),
        prio: Some(0),
        policy: Some(NfChainPolicy::Drop),
        ..Chain::default()
    }));
    let meta = |key| Expression::Named(NamedExpression::Meta(Meta { key }));
    for interface in ["lo".to_owned(), device.to_owned()] {
        batch.add(rule(vec![
            accept_if(
                meta(MetaKey::Oifname),
                Expression::String(Cow::Owned(interface)),
            ),
            Statement::Accept(None),
        ]));
    }
    batch.add(rule(vec![
        accept_if(meta(MetaKey::Mark), Expression::Number(TUNNEL_BYPASS_MARK)),
        Statement::Accept(None),
    ]));
    if allow_lan {
        let daddr = |protocol: &'static str| {
            Expression::Named(NamedExpression::Payload(Payload::PayloadField(
                PayloadField {
                    protocol: Cow::Borrowed(protocol),
                    field: Cow::Borrowed("daddr"),
                },
            )))
        };
        for (protocol, networks) in [("ip", LAN_V4), ("ip6", LAN_V6)] {
            for (addr, len) in networks {
                let prefix = Expression::Named(NamedExpression::Prefix(Prefix {
                    addr: Box::new(Expression::String(Cow::Borrowed(addr))),
                    len: *len,
                }));
                batch.add(rule(vec![
                    accept_if(daddr(protocol), prefix),
                    Statement::Accept(None),
                ]));
            }
        }
    }
    nftables::helper::apply_ruleset(&batch.to_nftables()).map_err(nft_error)
}

/// Removes the table.
pub(crate) fn unblock() -> Result<(), TunnelError> {
    let mut batch = Batch::new();
    let table = NfListObject::Table(Table {
        family: NfFamily::INet,
        name: Cow::Borrowed(TABLE),
        handle: None,
    });
    batch.add(table.clone());
    batch.delete(table);
    nftables::helper::apply_ruleset(&batch.to_nftables()).map_err(nft_error)
}
