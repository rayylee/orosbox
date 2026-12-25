use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use ipnet::IpNet;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::pb;
use crate::runtime::RuntimeError;

const PROXY_PORT: u16 = 3128;

#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub rules: Vec<Rule>,
    pub allow_all: bool,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub host: String,
    pub cidr: Option<IpNet>,
    pub port: Option<u16>,
}

impl Policy {
    pub fn from_proto(policy: &pb::node::v1::NetworkPolicy) -> Self {
        Self {
            allow_all: policy.allow_all,
            rules: policy
                .allow
                .iter()
                .map(|rule| Rule {
                    host: rule.host.to_ascii_lowercase(),
                    cidr: rule.cidr.parse().ok(),
                    port: if rule.port == 0 {
                        None
                    } else {
                        Some(rule.port as u16)
                    },
                })
                .collect(),
        }
    }

    pub fn allows(&self, host: &str, ip: IpAddr, port: u16) -> bool {
        if self.allow_all {
            return true;
        }
        let host = host.to_ascii_lowercase();
        self.rules.iter().any(|rule| rule.matches(&host, ip, port))
    }
}

impl Rule {
    fn matches(&self, host: &str, ip: IpAddr, port: u16) -> bool {
        let host_ok =
            self.host.is_empty() || host == self.host || host.ends_with(&format!(".{}", self.host));
        let cidr_ok = self.cidr.map_or(true, |net| net.contains(&ip));
        let port_ok = self.port.map_or(true, |allowed| allowed == port);
        host_ok && cidr_ok && port_ok
    }
}

pub struct SubnetAllocator {
    used: Mutex<HashSet<u8>>,
}

impl SubnetAllocator {
    pub fn new() -> Self {
        Self {
            used: Mutex::new(HashSet::new()),
        }
    }

    pub fn allocate(&self) -> Result<u8, RuntimeError> {
        let mut used = self
            .used
            .lock()
            .map_err(|_| RuntimeError::Internal("subnet allocator lock poisoned".to_string()))?;
        for index in 0..=255u8 {
            if !used.contains(&index) {
                used.insert(index);
                return Ok(index);
            }
        }
        Err(RuntimeError::Internal(
            "egress subnet pool exhausted".to_string(),
        ))
    }

    pub fn release(&self, index: u8) {
        if let Ok(mut used) = self.used.lock() {
            used.remove(&index);
        }
    }
}

pub struct EgressManager {
    subnets: Arc<SubnetAllocator>,
}

impl EgressManager {
    pub fn new() -> Self {
        Self {
            subnets: Arc::new(SubnetAllocator::new()),
        }
    }

    pub async fn start(
        self: &Arc<Self>,
        sandbox_id: &str,
        policy: Policy,
    ) -> Result<EgressHandle, RuntimeError> {
        let subnet = self.subnets.allocate()?;
        let host_if = format!("veth-xsbx-{subnet}");
        let peer_if = format!("vpeer-xsbx-{subnet}");
        let host_ip = Ipv4Addr::new(10, 200, subnet, 1);
        let peer_ip = Ipv4Addr::new(10, 200, subnet, 2);

        let netns_child = Command::new("unshare")
            .arg("-n")
            .arg("sleep")
            .arg("3600")
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| {
                self.subnets.release(subnet);
                RuntimeError::Internal(format!("spawn netns holder: {err}"))
            })?;
        let netns_pid = match netns_child.id() {
            Some(pid) => pid,
            None => {
                self.subnets.release(subnet);
                return Err(RuntimeError::Internal(
                    "netns holder has no pid".to_string(),
                ));
            }
        };

        if let Err(err) = setup_netns(netns_pid, &host_if, &peer_if, host_ip, peer_ip).await {
            let _ = Command::new("ip")
                .args(["link", "delete", &host_if])
                .output()
                .await;
            self.subnets.release(subnet);
            return Err(err);
        }

        let listener = match TcpListener::bind((host_ip, PROXY_PORT)).await {
            Ok(listener) => listener,
            Err(err) => {
                let _ = Command::new("ip")
                    .args(["link", "delete", &host_if])
                    .output()
                    .await;
                self.subnets.release(subnet);
                return Err(RuntimeError::Internal(format!(
                    "bind egress proxy {host_ip}:{PROXY_PORT}: {err}"
                )));
            }
        };

        let proxy_policy = policy;
        let proxy_task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let policy = proxy_policy.clone();
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(stream, policy).await {
                                tracing::debug!(error = %err, "egress connection ended");
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "egress accept failed");
                        break;
                    }
                }
            }
        });

        tracing::info!(
            sandbox_id,
            subnet,
            host_ip = %host_ip,
            peer_ip = %peer_ip,
            "egress netns ready"
        );

        Ok(EgressHandle {
            host_if,
            peer_if,
            host_ip,
            peer_ip,
            proxy_url: format!("http://{host_ip}:{PROXY_PORT}"),
            netns_pid,
            netns_child,
            proxy_task,
            subnets: self.subnets.clone(),
            subnet,
        })
    }
}

pub struct EgressHandle {
    pub host_if: String,
    pub peer_if: String,
    pub host_ip: Ipv4Addr,
    pub peer_ip: Ipv4Addr,
    pub proxy_url: String,
    pub netns_pid: u32,
    netns_child: Child,
    proxy_task: JoinHandle<()>,
    subnets: Arc<SubnetAllocator>,
    subnet: u8,
}

/// A tap device attached to the sandbox netns for a microVM's virtio NIC.
pub struct TapHandle {
    pub tap: String,
    /// CIDR the guest configures on its first NIC.
    pub guest_cidr: String,
    pub guest_ip: Ipv4Addr,
    pub gateway: Ipv4Addr,
}

impl EgressHandle {
    /// attach_tap turns the sandbox netns into a router between a tap device
    /// (the microVM's eth0) and the host veth, so the guest reaches the egress
    /// proxy and the host reaches the guest on the same /24 as a gVisor
    /// sandbox. The guest takes `10.200.<subnet>.3`; the netns answers ARP for
    /// the gateway on the tap and for the guest on the veth. Egress from the
    /// guest is enforced in the FORWARD chain: only the proxy port and replies
    /// to host-initiated connections pass.
    pub async fn attach_tap(&self) -> Result<TapHandle, RuntimeError> {
        let netns = format!("--net=/proc/{}/ns/net", self.netns_pid);
        let tap = format!("tap-xsbx-{}", self.subnet);
        let guest_ip = Ipv4Addr::new(10, 200, self.subnet, 3);
        let gateway = self.host_ip;
        let guest = guest_ip.to_string();
        let gw = gateway.to_string();
        let guest_route = format!("{guest}/32");
        let proxy_port = PROXY_PORT.to_string();
        ns(&netns, &["ip", "tuntap", "add", "mode", "tap", "dev", &tap], "create tap").await?;
        ns(&netns, &["ip", "link", "set", &tap, "up"], "bring up tap").await?;
        // Without this the connected /24 route on the veth would claim the
        // guest's address and proxy ARP on the veth would stay silent.
        ns(&netns, &["ip", "route", "add", &guest_route, "dev", &tap], "route guest via tap").await?;
        ns(
            &netns,
            &["sysctl", "-qw", "net.ipv4.ip_forward=1", "net.ipv4.conf.all.proxy_arp=1"],
            "enable forwarding and proxy ARP",
        )
        .await?;

        ns(&netns, &["iptables", "-P", "FORWARD", "DROP"], "lock down netns forwarding").await?;
        // Replies to host-initiated connections (the client proxy talking to a
        // sandbox service) ride on conntrack state when it is available.
        if ns(
            &netns,
            &["iptables", "-A", "FORWARD", "-m", "state", "--state", "ESTABLISHED,RELATED", "-j", "ACCEPT"],
            "allow established",
        )
        .await
        .is_err()
        {
            tracing::warn!(
                sandbox_subnet = self.subnet,
                "conntrack match unavailable; replies to host-initiated connections may be dropped"
            );
        }
        ns(
            &netns,
            &[
                "iptables", "-A", "FORWARD", "-i", &tap, "-o", &self.peer_if, "-d", &gw, "-p", "tcp",
                "--dport", &proxy_port, "-j", "ACCEPT",
            ],
            "allow guest to reach the egress proxy",
        )
        .await?;
        // The host veth is the only way in; anything from it goes to the guest.
        ns(
            &netns,
            &["iptables", "-A", "FORWARD", "-i", &self.peer_if, "-o", &tap, "-j", "ACCEPT"],
            "allow host to reach the guest",
        )
        .await?;

        tracing::info!(tap = %tap, guest_ip = %guest_ip, gateway = %gateway, "tap attached to sandbox netns");
        Ok(TapHandle {
            tap,
            guest_cidr: format!("{guest}/24"),
            guest_ip,
            gateway,
        })
    }

    pub async fn stop(mut self) {
        self.proxy_task.abort();
        let _ = self.netns_child.kill().await;
        let _ = self.netns_child.wait().await;
        let _ = Command::new("ip")
            .args(["link", "delete", &self.host_if])
            .output()
            .await;
        self.subnets.release(self.subnet);
    }
}

async fn setup_netns(
    pid: u32,
    host_if: &str,
    peer_if: &str,
    host_ip: Ipv4Addr,
    peer_ip: Ipv4Addr,
) -> Result<(), RuntimeError> {
    let pid_str = pid.to_string();
    let netns = format!("--net=/proc/{pid}/ns/net");
    let host_cidr = format!("{host_ip}/24");
    let peer_cidr = format!("{peer_ip}/24");
    let host_ip_str = host_ip.to_string();
    let proxy_port = PROXY_PORT.to_string();

    run_args(
        "ip",
        &[
            "link", "add", host_if, "type", "veth", "peer", "name", peer_if,
        ],
        "create veth",
    )
    .await?;
    run_args(
        "ip",
        &["link", "set", peer_if, "netns", pid_str.as_str()],
        "move veth peer",
    )
    .await?;
    run_args(
        "ip",
        &["addr", "add", host_cidr.as_str(), "dev", host_if],
        "assign host veth IP",
    )
    .await?;
    run_args("ip", &["link", "set", host_if, "up"], "bring up host veth").await?;

    run_args(
        "nsenter",
        &[
            netns.as_str(),
            "ip",
            "addr",
            "add",
            peer_cidr.as_str(),
            "dev",
            peer_if,
        ],
        "assign sandbox veth IP",
    )
    .await?;
    run_args(
        "nsenter",
        &[netns.as_str(), "ip", "link", "set", peer_if, "up"],
        "bring up sandbox veth",
    )
    .await?;
    run_args(
        "nsenter",
        &[netns.as_str(), "ip", "link", "set", "lo", "up"],
        "bring up sandbox lo",
    )
    .await?;
    run_args(
        "nsenter",
        &[
            netns.as_str(),
            "ip",
            "route",
            "add",
            "default",
            "via",
            host_ip_str.as_str(),
        ],
        "add sandbox default route",
    )
    .await?;

    // Best-effort lockdown: only the proxy port is reachable. If the host has
    // ip_forward enabled, these rules are the second line of defense.
    let _ = run_args(
        "nsenter",
        &[netns.as_str(), "iptables", "-P", "OUTPUT", "DROP"],
        "lock down netns output",
    )
    .await;
    // Replies to inbound connections (for example the client proxy connecting
    // to a sandbox service) must be allowed back out.
    if run_args(
        "nsenter",
        &[
            netns.as_str(),
            "iptables",
            "-A",
            "OUTPUT",
            "-m",
            "state",
            "--state",
            "ESTABLISHED,RELATED",
            "-j",
            "ACCEPT",
        ],
        "allow established",
    )
    .await
    .is_err()
    {
        // Fallback for kernels without the conntrack match: the host-side
        // veth IP is the only reachable address, so allow TCP back to it.
        let _ = run_args(
            "nsenter",
            &[
                netns.as_str(),
                "iptables",
                "-A",
                "OUTPUT",
                "-d",
                host_ip_str.as_str(),
                "-p",
                "tcp",
                "-j",
                "ACCEPT",
            ],
            "allow host tcp",
        )
        .await;
    }
    let _ = run_args(
        "nsenter",
        &[
            netns.as_str(),
            "iptables",
            "-A",
            "OUTPUT",
            "-d",
            host_ip_str.as_str(),
            "-p",
            "tcp",
            "--dport",
            proxy_port.as_str(),
            "-j",
            "ACCEPT",
        ],
        "allow proxy port",
    )
    .await;
    let _ = run_args(
        "nsenter",
        &[
            netns.as_str(),
            "iptables",
            "-A",
            "OUTPUT",
            "-d",
            "127.0.0.1",
            "-j",
            "ACCEPT",
        ],
        "allow loopback",
    )
    .await;

    Ok(())
}

/// Runs a command inside the sandbox netns held by the `unshare` process.
async fn ns(netns: &str, args: &[&str], what: &str) -> Result<(), RuntimeError> {
    let mut full = vec![netns];
    full.extend_from_slice(args);
    run_args("nsenter", &full, what).await
}

async fn run_args(program: &str, args: &[&str], what: &str) -> Result<(), RuntimeError> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let output = cmd
        .output()
        .await
        .map_err(|err| RuntimeError::Internal(format!("{what}: {err}")))?;
    if !output.status.success() {
        return Err(RuntimeError::Internal(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

async fn handle_connection(mut stream: TcpStream, policy: Policy) -> Result<(), RuntimeError> {
    let mut buf = Vec::with_capacity(4096);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Ok(());
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > 16 * 1024 {
            return Err(RuntimeError::Internal(
                "egress headers too large".to_string(),
            ));
        }
    }

    let text = String::from_utf8_lossy(&buf);
    let first = text.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if !method.eq_ignore_ascii_case("CONNECT") {
        stream
            .write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await?;
        return Ok(());
    }

    let (host, port) = parse_host_port(target)?;
    let addr = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|err| RuntimeError::Internal(format!("resolve {host}: {err}")))?
        .next()
        .ok_or_else(|| RuntimeError::Internal(format!("no address for {host}")))?;

    if !policy.allows(&host, addr.ip(), port) {
        tracing::info!(host = %host, port, ip = %addr.ip(), "egress denied");
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }

    tracing::info!(host = %host, port, ip = %addr.ip(), "egress allowed");
    let mut upstream = TcpStream::connect(addr).await?;
    stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    tokio::io::copy_bidirectional(&mut stream, &mut upstream).await?;
    Ok(())
}

fn parse_host_port(target: &str) -> Result<(String, u16), RuntimeError> {
    if let Some(rest) = target.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| RuntimeError::Internal("invalid CONNECT target".to_string()))?;
        let host = &rest[..end];
        let port = rest[end + 1..]
            .strip_prefix(':')
            .and_then(|value| value.parse().ok())
            .unwrap_or(443);
        return Ok((host.to_string(), port));
    }

    let (host, port) = match target.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().unwrap_or(443)),
        None => (target, 443),
    };
    if host.is_empty() {
        return Err(RuntimeError::Internal("empty CONNECT host".to_string()));
    }
    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn policy_matches_domain_and_port() {
        let policy = Policy {
            allow_all: false,
            rules: vec![Rule {
                host: "example.com".to_string(),
                cidr: None,
                port: Some(443),
            }],
        };
        let ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
        assert!(policy.allows("example.com", ip, 443));
        assert!(policy.allows("api.example.com", ip, 443));
        assert!(!policy.allows("example.com", ip, 80));
        assert!(!policy.allows("evil.com", ip, 443));
    }

    #[test]
    fn policy_matches_cidr() {
        let policy = Policy {
            allow_all: false,
            rules: vec![Rule {
                host: String::new(),
                cidr: Some("10.0.0.0/8".parse().unwrap()),
                port: Some(5432),
            }],
        };
        assert!(policy.allows("db.internal", IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)), 5432));
        assert!(!policy.allows(
            "db.internal",
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            5432
        ));
    }

    #[test]
    fn parse_connect_target() {
        assert_eq!(
            parse_host_port("example.com:443").unwrap(),
            ("example.com".into(), 443)
        );
        assert_eq!(
            parse_host_port("example.com").unwrap(),
            ("example.com".into(), 443)
        );
        assert_eq!(
            parse_host_port("[2001:db8::1]:8443").unwrap(),
            ("2001:db8::1".into(), 8443)
        );
    }
}
