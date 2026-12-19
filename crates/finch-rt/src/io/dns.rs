//! Explicit DNS transport for a single numeric server. A connected UDP socket
//! filters the response source. A validated truncated reply permits one TCP
//! retry with the identical query and remaining budget. Neither route uses
//! system lookup, modifies its policy, or caches answers.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};

use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{DNSClass, Name, RData, RecordType};
use hickory_proto::serialize::binary::{BinDecodable, BinDecoder};

use super::address::{split_endpoint, valid_labels};
use super::deadline::Deadline;
use super::dial;
use super::dns_wire::inspect;
use super::resolver::ResolveError::{self, *};
use crate::sched::poller_kqueue::PollDirection;

type Answer<T> = Result<T, ResolveError>;

fn attempt<T>(
    fd: RawFd,
    direction: PollDirection,
    deadline: Deadline,
    mut f: impl FnMut() -> std::io::Result<T>,
) -> Answer<T> {
    loop {
        deadline.remaining()?;
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if e.kind() == ErrorKind::WouldBlock => deadline.wait(&[(fd, direction)])?,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(dial::io_error(e).into()),
        }
    }
}

fn udp(server: SocketAddr, bytes: &[u8], deadline: Deadline) -> Answer<Vec<u8>> {
    let local = if server.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = UdpSocket::bind(local).map_err(dial::io_error)?;
    socket.set_nonblocking(true).map_err(dial::io_error)?;
    socket.connect(server).map_err(dial::io_error)?;
    let fd = socket.as_raw_fd();
    let sent = attempt(fd, PollDirection::Write, deadline, || socket.send(bytes))?;
    if sent != bytes.len() {
        return Err(ProtocolError);
    }
    let mut response = vec![0; 65_535];
    let count = attempt(fd, PollDirection::Read, deadline, || {
        socket.recv(&mut response)
    })?;
    response.truncate(count);
    Ok(response)
}

fn tcp(server: SocketAddr, request: &[u8], deadline: Deadline) -> Answer<Vec<u8>> {
    let mut stream = dial::tcp(&[server], deadline)?;
    let fd = stream.as_raw_fd();
    let size = u16::try_from(request.len()).map_err(|_| ProtocolError)?;
    for mut part in [&size.to_be_bytes()[..], request] {
        while !part.is_empty() {
            let n = attempt(fd, PollDirection::Write, deadline, || stream.write(part))?;
            if n == 0 {
                return Err(ProtocolError);
            }
            part = &part[n..];
        }
    }
    let mut read = |mut part: &mut [u8]| -> Answer<()> {
        while !part.is_empty() {
            let n = attempt(fd, PollDirection::Read, deadline, || stream.read(part))?;
            if n == 0 {
                return Err(ProtocolError);
            }
            part = &mut part[n..];
        }
        Ok(())
    };
    let mut prefix = [0; 2];
    read(&mut prefix)?;
    let mut response = vec![0; usize::from(u16::from_be_bytes(prefix))];
    read(&mut response)?;
    Ok(response)
}

fn validated_truncation(bytes: &[u8], id: u16, question: &Query) -> Answer<bool> {
    let truncated = inspect(bytes, id)?;
    let mut decoder = BinDecoder::new(bytes);
    decoder.read_slice(12).map_err(|_| ProtocolError)?;
    let echoed = Query::read(&mut decoder).map_err(|_| ProtocolError)?;
    if echoed != *question {
        return Err(ProtocolError);
    }
    Ok(truncated)
}

/// Follow only the aliases rooted at the requested owner. Detect loops,
/// inconsistent targets and chains longer than eight links, irrespective
/// of record order. No extra network queries are made for aliases.
fn owners(message: &Message, name: &Name) -> Answer<Vec<Name>> {
    let mut owners = vec![name.clone()];
    let mut owner = name;
    loop {
        let mut next: Option<&Name> = None;
        for record in &message.answers {
            if record.dns_class != DNSClass::IN {
                return Err(ProtocolError);
            }
            if &record.name == owner
                && let RData::CNAME(alias) = &record.data
            {
                if next.is_some_and(|n| n != &alias.0) {
                    return Err(ProtocolError);
                }
                next = Some(&alias.0);
            }
        }
        let Some(alias) = next else { return Ok(owners) };
        if owners.len() >= 9 || owners.contains(alias) {
            return Err(ProtocolError);
        }
        owners.push(alias.clone());
        owner = alias;
    }
}

fn append_bytes(out: &mut Vec<u8>, data: &[u8]) -> Answer<()> {
    let n = u16::try_from(data.len()).map_err(|_| ProtocolError)?;
    out.extend(n.to_be_bytes());
    out.extend(data);
    Ok(())
}

/// Copy only the selected records and applicable aliases to a bounded,
/// pointer-free buffer. All integer fields use network order. TXT strings
/// remain separate byte sequences, including non-UTF-8 and empty strings.
fn records(reply: &[u8], question: &Query) -> Answer<Vec<u8>> {
    let message = Message::from_vec(reply).map_err(|_| ProtocolError)?;
    if message.queries.as_slice() != std::slice::from_ref(question) {
        return Err(ProtocolError);
    }
    match message.metadata.response_code {
        ResponseCode::NoError => {}
        ResponseCode::NXDomain => return Err(NxDomain),
        ResponseCode::ServFail => return Err(TemporaryFailure(2)),
        ResponseCode::Refused => return Err(Refused(5)),
        ResponseCode::FormErr => return Err(ProtocolError),
        code => return Err(ResolverFailure(i32::from(u16::from(code)))),
    }
    let names = owners(&message, question.name())?;
    let mut out = Vec::new();
    for record in message.answers {
        let ty = record.record_type();
        if !names.contains(&record.name) || (ty != question.query_type() && ty != RecordType::CNAME)
        {
            continue;
        }
        let mut data = Vec::new();
        match record.data {
            RData::A(ip) => data.extend(ip.0.octets()),
            RData::AAAA(ip) => data.extend(ip.0.octets()),
            RData::CNAME(alias) => data.extend(alias.0.to_ascii().as_bytes()),
            RData::PTR(ptr) => data.extend(ptr.0.to_ascii().as_bytes()),
            RData::MX(mx) => {
                data.extend(mx.preference.to_be_bytes());
                data.extend(mx.exchange.to_ascii().as_bytes());
            }
            RData::SRV(srv) => {
                data.extend(srv.priority.to_be_bytes());
                data.extend(srv.weight.to_be_bytes());
                data.extend(srv.port.to_be_bytes());
                data.extend(srv.target.to_ascii().as_bytes());
            }
            RData::TXT(txt) => {
                for part in &txt.txt_data {
                    data.push(u8::try_from(part.len()).map_err(|_| ProtocolError)?);
                    data.extend(part.as_ref());
                }
            }
            _ => return Err(ProtocolError),
        }
        append_bytes(&mut out, record.name.to_ascii().as_bytes())?;
        out.extend(u16::from(ty).to_be_bytes());
        out.extend(record.ttl.to_be_bytes());
        append_bytes(&mut out, &data)?;
    }
    Ok(out)
}

pub(super) fn query(server: &str, host: &str, kind: i64, deadline: Deadline) -> Answer<Vec<u8>> {
    deadline.remaining()?;
    let (target, port) = split_endpoint(server, false).ok_or(InvalidHost)?;
    let server = dial::numeric(target, port).map_err(|_| InvalidHost)?;
    if !host.is_ascii() {
        return Err(InternationalName);
    }
    let ty = match kind {
        1 => RecordType::A,
        28 => RecordType::AAAA,
        12 => RecordType::PTR,
        5 => RecordType::CNAME,
        15 => RecordType::MX,
        33 => RecordType::SRV,
        16 => RecordType::TXT,
        _ => return Err(ProtocolError),
    };
    if !valid_labels(host.strip_suffix('.').unwrap_or(host), true) {
        return Err(InvalidHost);
    }
    let mut name = Name::from_ascii(host).map_err(|_| InvalidHost)?;
    name.set_fqdn(true);
    let question = Query::query(name, ty);
    let mut random = [0; 2];
    getrandom::fill(&mut random).map_err(|_| ResolverFailure(libc::EIO))?;
    let id = u16::from_ne_bytes(random);
    let mut message = Message::new(id, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    message.add_query(question.clone());
    let request = message.to_vec().map_err(|_| ProtocolError)?;
    let mut reply = udp(server, &request, deadline)?;
    if validated_truncation(&reply, id, &question)? {
        reply = tcp(server, &request, deadline).map_err(|error| match error {
            Cancelled | TimedOut => error,
            _ => ProtocolError,
        })?;
        if validated_truncation(&reply, id, &question)? {
            return Err(ProtocolError);
        }
    }
    deadline.remaining()?;
    records(&reply, &question)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use hickory_proto::rr::{Record, rdata::CNAME};

    fn aliases(count: usize) -> Message {
        let mut reply = Message::new(7, MessageType::Response, OpCode::Query);
        for i in 0..count {
            let from = Name::from_ascii(format!("bird{i}.test.")).unwrap();
            let to = Name::from_ascii(format!("bird{}.test.", i + 1)).unwrap();
            reply
                .answers
                .push(Record::from_rdata(from, 30, RData::CNAME(CNAME(to))));
        }
        reply
    }

    #[test]
    fn bounded_alias_chain_rejects_cycles_and_conflicts() {
        let name = Name::from_ascii("bird0.test.").unwrap();
        let mut ok = aliases(8);
        assert_eq!(owners(&ok, &name).unwrap().len(), 9);
        ok.answers.reverse();
        assert_eq!(owners(&ok, &name).unwrap().len(), 9);
        assert_eq!(owners(&aliases(9), &name), Err(ProtocolError));
        let mut cyclic = aliases(1);
        let second = Name::from_ascii("bird1.test.").unwrap();
        cyclic.answers.push(Record::from_rdata(
            second,
            0,
            RData::CNAME(CNAME(name.clone())),
        ));
        assert_eq!(owners(&cyclic, &name), Err(ProtocolError));
        let mut conflict = aliases(1);
        conflict.answers.push(Record::from_rdata(
            name.clone(),
            0,
            RData::CNAME(CNAME(Name::root())),
        ));
        assert_eq!(owners(&conflict, &name), Err(ProtocolError));
    }
}
