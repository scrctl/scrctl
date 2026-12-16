//! Offline-compatible adapter for the development probe's negotiation pipe.
//! Only public media descriptions cross this pipe. No connection credentials.
use rfb_engine::apple_media::negotiation::{Layout, Negotiation};
use std::io::{self, Read, Write};

fn answer() -> io::Result<Vec<u8>> {
    let mut n = [0; 2];
    io::stdin().read_exact(&mut n)?;
    let mut data = vec![0; usize::from(u16::from_be_bytes(n))];
    io::stdin().read_exact(&mut data)?;
    Ok(data)
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let layout = match std::env::args().nth(1).as_deref() {
        Some("--pipe") => Layout::Single,
        Some("--tiles") => Layout::FourStrips,
        _ => return Err("expected --pipe or --tiles".into()),
    };
    let exchange = Negotiation::new(layout).ok_or("could not generate offers")?;
    let mut out = io::stdout().lock();
    for data in [&exchange.audio, &exchange.video] {
        out.write_all(&u16::try_from(data.len())?.to_be_bytes())?;
        out.write_all(data)?;
    }
    out.flush()?;
    let response = exchange
        .accept(&answer()?, &answer()?)
        .ok_or("unsupported media answer")?;
    out.write_all(&response.remote_ssrc.to_be_bytes())?;
    out.write_all(&[response.payload_type | if layout == Layout::FourStrips { 128 } else { 0 }])?;
    out.write_all(&response.local_ssrc.to_be_bytes())?;
    out.flush()?;
    Ok(())
}
