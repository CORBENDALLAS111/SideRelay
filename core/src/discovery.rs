//! Experimental directed DNS-SD discovery. Standard Bonjour remains active.
//! No changes to device security settings or pairing consent.
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};
use tokio::net::UdpSocket;

const TTL: u32 = 30;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid DNS-SD record")
}

fn name(labels: &[&str]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for label in labels {
        if label.is_empty() || label.len() > 63 || label.contains('.') {
            return Err(invalid());
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    if out.len() > 255 {
        return Err(invalid());
    }
    Ok(out)
}

fn record(
    out: &mut Vec<u8>,
    owner: &[u8],
    kind: u16,
    unique: bool,
    data: &[u8],
) -> io::Result<()> {
    out.extend_from_slice(owner);
    out.extend_from_slice(&kind.to_be_bytes());
    let class: u16 = if unique { 0x8001 } else { 1 };
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&TTL.to_be_bytes());
    let len = u16::try_from(data.len()).map_err(|_| invalid())?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(data);
    Ok(())
}

fn packet(
    id: &str,
    port: u16,
    txt: &[(String, String)],
    ip: Ipv4Addr,
) -> io::Result<Vec<u8>> {
    let service = name(&["_remotepairing-pairable-host", "_tcp", "local"])?;
    let instance = name(&[id, "_remotepairing-pairable-host", "_tcp", "local"])?;
    let hostname = format!("sr-{id}");
    let host = name(&[&hostname, "local"])?;
    let mut srv = vec![0, 0, 0, 0];
    srv.extend_from_slice(&port.to_be_bytes());
    srv.extend_from_slice(&host);
    let mut text = Vec::new();
    for (key, value) in txt {
        let field = format!("{key}={value}");
        text.push(u8::try_from(field.len()).map_err(|_| invalid())?);
        text.extend_from_slice(field.as_bytes());
    }
    if text.is_empty() {
        text.push(0);
    }
    let mut out = vec![0, 0, 0x84, 0, 0, 0, 0, 4, 0, 0, 0, 0];
    record(&mut out, &service, 12, false, &instance)?;
    record(&mut out, &instance, 33, true, &srv)?;
    record(&mut out, &instance, 16, true, &text)?;
    record(&mut out, &host, 1, true, &ip.octets())?;
    if out.len() > 1232 {
        return Err(invalid());
    }
    Ok(out)
}

pub struct DirectedDiscovery {
    socket: UdpSocket,
    packet: Vec<u8>,
}

impl DirectedDiscovery {
    pub async fn new(
        target: IpAddr,
        port: u16,
        id: &str,
        txt: &serde_json::Value,
    ) -> io::Result<Self> {
        let IpAddr::V4(target) = target else {
            return Err(invalid());
        };
        if !target.is_private() {
            return Err(invalid());
        }
        let pairs: Vec<(String, String)> =
            serde_json::from_value(txt.clone()).map_err(|_| invalid())?;
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        socket.connect(SocketAddr::from((target, 5353))).await?;
        let IpAddr::V4(source) = socket.local_addr()?.ip() else {
            return Err(invalid());
        };
        if source.is_unspecified() || source.is_loopback() || source == target {
            return Err(invalid());
        }
        socket.set_ttl(255)?;
        Ok(Self {
            socket,
            packet: packet(id, port, &pairs, source)?,
        })
    }

    pub async fn send(&self) -> io::Result<usize> {
        self.socket.send(&self.packet).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_name(data: &[u8], pos: &mut usize) -> String {
        let mut labels = Vec::new();
        loop {
            let len = usize::from(data[*pos]);
            *pos += 1;
            if len == 0 {
                return labels.join(".");
            }
            labels.push(std::str::from_utf8(&data[*pos..*pos + len]).unwrap());
            *pos += len;
        }
    }

    #[test]
    fn advertises_actual_listener_and_address() {
        let txt = vec![("name".to_string(), "SideRelay".to_string())];
        let data = packet("test-host", 49321, &txt, Ipv4Addr::new(192, 168, 1, 2)).unwrap();
        assert_eq!(&data[..12], &[0, 0, 0x84, 0, 0, 0, 0, 4, 0, 0, 0, 0]);
        let mut offset = 12;
        let mut records = Vec::new();
        for _ in 0..4 {
            let owner = read_name(&data, &mut offset);
            let kind = u16::from_be_bytes(data[offset..offset + 2].try_into().unwrap());
            let class = u16::from_be_bytes(data[offset + 2..offset + 4].try_into().unwrap());
            let ttl = u32::from_be_bytes(data[offset + 4..offset + 8].try_into().unwrap());
            let len = u16::from_be_bytes(data[offset + 8..offset + 10].try_into().unwrap());
            offset += 10;
            let value = &data[offset..offset + usize::from(len)];
            offset += usize::from(len);
            assert_eq!(ttl, TTL);
            records.push((owner, kind, class, value));
        }
        assert_eq!(offset, data.len());
        assert_eq!(records[0].0, "_remotepairing-pairable-host._tcp.local");
        assert_eq!((records[0].1, records[0].2), (12, 1));
        let mut pos = 0;
        assert_eq!(
            read_name(records[0].3, &mut pos),
            "test-host._remotepairing-pairable-host._tcp.local"
        );
        assert_eq!((records[1].1, records[1].2), (33, 0x8001));
        assert_eq!(&records[1].3[..6], &[0, 0, 0, 0, 0xc0, 0xa9]);
        let mut pos = 6;
        assert_eq!(read_name(records[1].3, &mut pos), "sr-test-host.local");
        assert_eq!((records[2].1, records[2].2), (16, 0x8001));
        assert_eq!(records[2].3, b"\x0ename=SideRelay");
        assert_eq!((records[3].1, records[3].2), (1, 0x8001));
        assert_eq!(records[3].3, &[192, 168, 1, 2]);
    }

    #[test]
    fn rejects_oversized_txt() {
        let txt = vec![("name".to_string(), "x".repeat(256))];
        assert!(packet("host", 49321, &txt, Ipv4Addr::LOCALHOST).is_err());
    }

    #[tokio::test]
    async fn rejects_public_target() {
        let txt = serde_json::json!([]);
        assert!(
            DirectedDiscovery::new("8.8.8.8".parse().unwrap(), 49321, "host", &txt)
                .await
                .is_err()
        );
    }
}
