//! Numeric network values and endpoint syntax. Only the connect and bind
//! paths resolve an interface name. Parsing and printing perform no I/O.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::batteries::input::{Flag, NewText, Present, buffer_export};
use crate::collections::string::string_from_str;
use finch_abi::ObjHeader;

type Text<'a> = Result<&'a str, std::str::Utf8Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Host<'a> {
    Address(IpAddr, Option<&'a str>),
    Name(&'a str),
}

/// Reject legacy short/octal/hexadecimal IPv4 spellings, even if the
/// selected OS name service would accept them as numeric addresses.
pub(crate) fn classify_host(name: &str) -> Option<Host<'_>> {
    if let Ok(address) = name.parse() {
        return Some(Host::Address(address, None));
    }
    if let Some((ip, zone)) = name.split_once('%') {
        let address = ip.parse::<Ipv6Addr>().ok()?;
        if zone.is_empty()
            || zone.len() >= libc::IF_NAMESIZE
            || !zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || zone == "."
            || zone == ".."
            || (zone.bytes().all(|b| b.is_ascii_digit()) && zone.parse::<u32>().ok()? == 0)
        {
            return None;
        }
        return Some(Host::Address(address.into(), Some(zone)));
    }
    let domain = name.strip_suffix('.').unwrap_or(name);
    if !valid_labels(domain)
        || domain.split('.').all(|label| {
            label.bytes().all(|b| b.is_ascii_digit())
                || label
                    .strip_prefix("0x")
                    .or_else(|| label.strip_prefix("0X"))
                    .is_some_and(|suffix| suffix.bytes().all(|b| b.is_ascii_hexdigit()))
        })
    {
        return None;
    }
    Some(Host::Name(name))
}

fn valid_labels(domain: &str) -> bool {
    domain.len() <= 253
        && domain.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// A destination uses a nonzero port. Binding also accepts an empty
/// host (IPv4 wildcard) and an ephemeral port.
pub(crate) fn split_endpoint(input: &str, bind: bool) -> Option<(Host<'_>, u16)> {
    let (host, port) = input.rsplit_once(':')?;
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port.parse::<u16>().ok()?;
    if !bind && port == 0 {
        return None;
    }
    let target = if let Some(bracketed) = host.strip_prefix('[') {
        match classify_host(bracketed.strip_suffix(']')?)? {
            address @ Host::Address(IpAddr::V6(_), _) => address,
            _ => return None,
        }
    } else if bind && host.is_empty() {
        Host::Address(Ipv4Addr::UNSPECIFIED.into(), None)
    } else if host.contains(':') {
        return None;
    } else {
        classify_host(host)?
    };
    Some((target, port))
}

pub(crate) fn words(ip: IpAddr) -> (u8, u64, u64) {
    match ip {
        IpAddr::V4(v4) => (1, 0, u64::from(u32::from(v4))),
        IpAddr::V6(v6) => {
            let bits = u128::from(v6);
            (0, (bits >> 64) as u64, bits as u64)
        }
    }
}

pub(crate) fn from_words(v4: u8, high: u64, low: u64) -> Option<IpAddr> {
    match v4 {
        1 if high == 0 => Some(Ipv4Addr::from(u32::try_from(low).ok()?).into()),
        0 => Some(Ipv6Addr::from((u128::from(high) << 64) | u128::from(low)).into()),
        _ => None,
    }
}

buffer_export! {
    #[builtin("ip", Allocate)]
    fn rt_ip_parse(text: text)
        out(v4: Flag, high: u64, low: u64) -> Present => parse, 0;
}
fn parse(text: Text<'_>, v4: &mut u8, high: &mut u64, low: &mut u64) -> u8 {
    let Some(ip) = text.ok().and_then(|text| text.parse().ok()) else {
        return 0;
    };
    (*v4, *high, *low) = words(ip);
    1
}

buffer_export! {
    #[builtin("ip", Allocate)]
    fn rt_ip_parse_endpoint(text: text)
        out(v4: Flag, high: u64, low: u64, port: i64, zone: NewText) -> Present => parse_endpoint, 0;
}
fn parse_endpoint(
    text: Text<'_>,
    v4: &mut u8,
    high: &mut u64,
    low: &mut u64,
    port: &mut i64,
    zone: &mut *mut ObjHeader,
) -> u8 {
    let Some((Host::Address(ip, scope), number)) = text
        .ok()
        .filter(|s| !s.starts_with(':'))
        .and_then(|s| split_endpoint(s, true))
    else {
        return 0;
    };
    (*v4, *high, *low) = words(ip);
    *port = i64::from(number);
    *zone = string_from_str(scope.unwrap_or("")).cast();
    1
}

buffer_export! {
    #[builtin("io", Allocate)]
    fn rt_ip_valid_host(text: text) -> Flag => valid_host;
}
fn valid_host(text: Text<'_>) -> u8 {
    u8::from(text.ok().and_then(classify_host).is_some())
}

#[builtin("ip", Allocate)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_ip_describe(v4: Flag, high: u64, low: u64) -> NewText {
    from_words(v4, high, low).map_or(core::ptr::null_mut(), |ip| {
        string_from_str(&ip.to_string()).cast()
    })
}

/// Keep the leading `prefix` bits of a word. Negative widths mean that
/// the prefix ended in a previous word. Widths above 64 include this
/// entire word. No full-width shift is ever evaluated.
#[builtin("ip", Pure)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_ip_mask(word: u64, prefix: i64) -> u64 {
    match prefix {
        ..=0 => 0,
        1..=63 => word & (u64::MAX << (64 - prefix)),
        _ => word,
    }
}
