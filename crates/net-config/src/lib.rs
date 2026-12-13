//! Port forwarding syntax shared by the supervisor and the network process.
use anyhow::{Context, Result, ensure};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

fn range(s: &str) -> Result<(u16, u16)> {
    let (a, b) = s.split_once('-').unwrap_or((s, s));
    let (a, b) = (a.parse()?, b.parse()?);
    ensure!(a > 0 && b >= a, "invalid port range {s:?}");
    Ok((a, b))
}

/// Expand a single protocol's list into (listen address, guest port) pairs.
pub fn forwards(list: &str) -> Result<Vec<(SocketAddr, u16)>> {
    let mut rules = vec![];
    if list == "none" {
        return Ok(rules);
    }
    for spec in list.split(',') {
        let (ip, ports) = match spec.split_once('/') {
            Some((ip, ports)) => (ip.parse::<IpAddr>().context("invalid bind IP")?, ports),
            None => (Ipv4Addr::UNSPECIFIED.into(), spec),
        };
        let (host, guest) = ports.split_once(':').unwrap_or((ports, ports));
        let (a, b) = range(host).with_context(|| format!("invalid host ports in {spec:?}"))?;
        let (c, d) = range(guest).with_context(|| format!("invalid guest ports in {spec:?}"))?;
        ensure!(b - a == d - c, "port range lengths must match in {spec:?}");
        ensure!(
            rules.len() + usize::from(b - a) < 256,
            "at most 256 listeners per protocol"
        );
        rules.extend((a..=b).zip(c..=d).map(|(h, g)| (SocketAddr::new(ip, h), g)));
    }
    Ok(rules)
}

/// Convert one CLI -p argument to (is UDP, forwarding list entry).
pub fn publish(raw: &str) -> Result<(bool, String)> {
    let (body, proto) = raw.split_once('/').unwrap_or((raw, "tcp"));
    ensure!(
        matches!(proto, "tcp" | "udp"),
        "expected /tcp or /udp in {raw:?}"
    );
    let (listen, guest) = body.rsplit_once(':').context("expected [IP:]HOST:GUEST")?;
    let guest: u16 = guest.parse().context("invalid guest port")?;
    let (prefix, host) = if listen.contains(':') {
        let addr: SocketAddr = listen.parse().context("expected IP:HOST or [IPv6]:HOST")?;
        ensure!(!listen.contains('%'), "scoped bind IPs are unsupported");
        (format!("{}/", addr.ip()), addr.port())
    } else {
        (String::new(), listen.parse().context("invalid host port")?)
    };
    ensure!(host > 0 && guest > 0, "port must be positive in {raw:?}");
    Ok((proto == "udp", format!("{prefix}{host}:{guest}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_ports_use_the_listener_grammar() {
        for (arg, udp, bind) in [
            ("2222:22", false, "0.0.0.0:2222"),
            ("127.0.0.1:2222:22/tcp", false, "127.0.0.1:2222"),
            ("[::1]:2222:22/udp", true, "[::1]:2222"),
        ] {
            let (is_udp, rule) = publish(arg).unwrap();
            assert_eq!(is_udp, udp);
            assert_eq!(forwards(&rule).unwrap(), [(bind.parse().unwrap(), 22)]);
        }
        for arg in [
            "22",
            "0:22",
            "1:0",
            "1:22/http",
            "::1:2222:22",
            "[fe80::1%3]:2222:22",
        ] {
            assert!(publish(arg).is_err(), "{arg}");
        }
    }

    #[test]
    fn ranges_are_bounded_across_the_whole_list() {
        let rules = forwards("::1/80:8080,5000-5002:100-102,9000").unwrap();
        assert_eq!(rules[0], ("[::1]:80".parse().unwrap(), 8080));
        assert_eq!(rules[3], ("0.0.0.0:5002".parse().unwrap(), 102));
        assert_eq!(rules[4], ("0.0.0.0:9000".parse().unwrap(), 9000));
        assert!(forwards("none").unwrap().is_empty());
        assert_eq!(forwards("1-255,65535").unwrap().len(), 256);
        for list in [
            "",
            "1-3:2",
            "3-1",
            "1-256,257",
            "1-65535",
            "none,22",
            "~22",
            "eth0/22",
        ] {
            assert!(forwards(list).is_err(), "{list}");
        }
    }
}
