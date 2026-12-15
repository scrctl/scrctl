//! Verify command support and the initial media notification without saving frames.
use rfb_engine::apple_media::AppleMediaStartup;
use rfb_engine::handshake::MacSessionChoice;
use rfb_engine::session::{Event, SessionConfig};
use rfb_proto::apple_display::{DisplayMode, SingleSdrDisplay};
use std::time::Duration;
use tokio::time::timeout;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = std::env::args()
        .nth(1)
        .ok_or("usage: apple_media_probe <host>")?;
    let mut config = SessionConfig::new(host, 5900);
    config.apple_session = true;
    config.mac_session_choice = Some(MacSessionChoice::Guest);
    println!("requesting Apple screen sharing permission");
    let startup = timeout(Duration::from_secs(90), AppleMediaStartup::connect(config)).await??;
    println!(
        "connected: size={:?}, display+media={}",
        startup.session.size(),
        startup.supports_virtual_display_media()
    );
    if !startup.supports_virtual_display_media() {
        startup.session.disconnect().await;
        return Err("server did not advertise the two required commands".into());
    }
    let display = SingleSdrDisplay {
        modes: &[DisplayMode {
            width: 1920,
            height: 1080,
            hidpi: false,
        }],
        dynamic_resolution: false,
    };
    startup.request_virtual_display(&display).await?;
    println!("queued single-display SDR request");
    let startup = startup.with_event_handler(|event| match event {
        Event::Resized { width, height } => println!("resize {width}x{height}"),
        Event::Disconnected { kind, .. } => println!("disconnect {kind:?}"),
        _ => {}
    });
    let result = timeout(Duration::from_secs(15), startup.prepare()).await;
    let ready = result?.map_err(|e| format!("media startup: {e:?}"))?;
    println!("server media notification received; both sockets bound");
    drop(ready);
    Ok(())
}
