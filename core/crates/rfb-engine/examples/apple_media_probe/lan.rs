//! macOS development viewer. Keep RFB on a pinned OpenSSH stdio channel.
//! The short-lived return path transfers only the original SRTP datagrams.
use super::{Helper, PathMedia, Result};
use rfb_engine::apple_media::AppleMediaSockets;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::OwnedFd;
use std::process::{Command, Stdio};
use tokio::io::AsyncReadExt;
use tokio::net::{UdpSocket, UnixStream};

pub struct Lan {
    host: Ipv4Addr,
    user: String,
    alias: Option<Ipv4Addr>,
    children: Vec<Helper>,
    relay: Option<UnixStream>,
}

// Only serve the two Apple loopback media sockets, only towards this SSH
// peer. Never listen on a public interface. EOF of the SSH pipe ends the pair.
const RETURN_MEDIA: &str = r#"
import os,select,socket,struct,sys,time
client,_,server,_=os.environ["SSH_CONNECTION"].split()
routes={}
reliable=sys.argv[5]=="stream"
for src,dst in zip(sys.argv[1:3],sys.argv[3:5]):
    src,dst=int(src),int(dst)
    if src not in (5900,5901,5902) or not 1024<=dst<=65535: sys.exit(2)
    rx=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)
    rx.setsockopt(socket.SOL_SOCKET,socket.SO_RCVBUF,1048576)
    rx.bind(("127.0.0.1",src))
    rx.connect(("127.0.0.1",src))
    if reliable:
        routes[rx]=src
        continue
    tx=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)
    tx.bind((server,0))
    tx.connect((client,dst))
    routes[rx]=tx
if reliable: sys.stdout.buffer.write(b"HPv1")
else: sys.stdout.buffer.write(struct.pack("!HH",*(s.getsockname()[1] for s in routes.values())))
sys.stdout.flush()
end=time.monotonic()+3600
# The connected receive socket would reflect feedback to itself.
# A separate ephemeral loopback source reaches the unconnected AVConference socket.
if reliable:
    feedback=socket.socket(socket.AF_INET,socket.SOCK_DGRAM)
    feedback.bind(("127.0.0.1",0))
    feedback.connect(("127.0.0.1",int(sys.argv[2])))
    pending=b""
while time.monotonic()<end:
    ready=select.select([0,*routes],[],[],2)[0]
    if 0 in ready:
        if not reliable: break
        chunk=os.read(0,26-len(pending))
        if not chunk: break
        pending+=chunk
        if len(pending)==26:
            if pending[:4]!=bytes([129,206,0,2]): sys.exit(4)
            feedback.send(pending)
            pending=b""
        ready.remove(0)
    for rx in ready:
        try:
            data=rx.recv(65535)
            if reliable:
                if routes[rx]==int(sys.argv[2]):
                    frame=memoryview(struct.pack("!H",len(data))+data)
                    while frame:
                        sent=os.write(1,frame)
                        if sent<=0: sys.exit(3)
                        frame=frame[sent:]
            else: routes[rx].send(data)
        except (ConnectionRefusedError,BlockingIOError): pass
"#;

impl Lan {
    pub fn new(target: &str, alias: Option<&str>) -> Result<Self> {
        let (user, host) = target.split_once('@').ok_or("expected SSH user@IPv4")?;
        let host: Ipv4Addr = host.parse()?;
        if user.is_empty()
            || user.len() > 63
            || user.starts_with('-')
            || !user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || !host.is_private()
        {
            return Err("expected a LAN SSH user@IPv4".into());
        }
        Ok(Self {
            host,
            user: user.into(),
            alias: alias.map(str::parse).transpose()?,
            children: vec![],
            relay: None,
        })
    }

    fn ssh(&self, forward: bool) -> Command {
        let mut cmd = Command::new("/usr/bin/ssh");
        cmd.args([
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=7",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oClearAllForwardings=yes",
            "-oServerAliveInterval=5",
            "-oServerAliveCountMax=2",
        ]);
        if let Some(alias) = self.alias {
            cmd.arg(format!("-oHostKeyAlias={alias}"));
        }
        if forward {
            cmd.args(["-W", "127.0.0.1:5900"]);
        }
        cmd.arg(format!("{}@{}", self.user, self.host));
        cmd
    }

    fn start(&mut self, mut cmd: Command) -> io::Result<UnixStream> {
        let (app, child) = std::os::unix::net::UnixStream::pair()?;
        app.set_nonblocking(true)?;
        let input: OwnedFd = child.try_clone()?.into();
        let output: OwnedFd = child.into();
        self.children.push(Helper(
            cmd.stdin(Stdio::from(input))
                .stdout(Stdio::from(output))
                .spawn()?,
        ));
        UnixStream::from_std(app)
    }

    pub fn control(&mut self) -> io::Result<UnixStream> {
        self.start(self.ssh(true))
    }

    pub async fn media(&mut self, a: u16, v: u16, direct_udp: bool) -> io::Result<PathMedia> {
        if ![a, v].iter().all(|p| (5900..=5902).contains(p)) || a == v {
            return Err(io::Error::other(format!("unexpected media ports {a}/{v}")));
        }
        if !direct_udp {
            let mut cmd = self.ssh(false);
            cmd.arg(format!(
                "/usr/bin/python3 -I -u -c '{RETURN_MEDIA}' {a} {v} 1024 1025 stream"
            ));
            let mut pipe = self.start(cmd)?;
            if pipe.read_u32().await? != u32::from_be_bytes(*b"HPv1") {
                return Err(io::Error::other("invalid media relay"));
            }
            eprintln!("SSH control active; reliable SRTP transport");
            return Ok(PathMedia::Reliable(pipe));
        }
        let audio = UdpSocket::bind("0.0.0.0:0").await?;
        let video = UdpSocket::bind("0.0.0.0:0").await?;
        let mut cmd = self.ssh(false);
        cmd.arg(format!(
            "/usr/bin/python3 -I -u -c '{RETURN_MEDIA}' {a} {v} {} {} udp",
            audio.local_addr()?.port(),
            video.local_addr()?.port()
        ));
        let mut link = self.start(cmd)?;
        let ap = link.read_u16().await?;
        let vp = link.read_u16().await?;
        if ap < 1024 || vp < 1024 || ap == vp {
            return Err(io::Error::other("invalid relay ports"));
        }
        audio.connect((self.host, ap)).await?;
        video.connect((self.host, vp)).await?;
        // The process owns the relay until the control session ends.
        self.relay = Some(link);
        eprintln!("SSH control active; connected LAN SRTP sockets");
        Ok(PathMedia::Datagram(AppleMediaSockets { audio, video }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_lan_targets_only() {
        for name in [
            "root@localhost",
            "@10.1.1.1",
            "-oBad@10.1.1.1",
            "a;sh@10.1.1.1",
            "a@127.0.0.1",
            "a@8.8.8.8",
        ] {
            assert!(Lan::new(name, None).is_err());
        }
        assert!(Lan::new("tester@192.168.0.2", Some("bad")).is_err());
        assert!(Lan::new("tester@192.168.0.2", None).is_ok());
        assert!(!RETURN_MEDIA.contains('\''));
    }
}
