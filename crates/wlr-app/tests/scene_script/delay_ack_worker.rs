//! First-party adversarial protocol fixture compiled directly with rustc.
//! Echoes the initial typed candidate, then withholds the commit ACK until killed.
use std::{
    io::{self, Read, Write},
    thread,
    time::Duration,
};
fn read_frame(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    if length == 0 || length > 4 * 1024 * 1024 + 256 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0; length];
    input.read_exact(&mut payload)?;
    Ok(payload)
}
fn main() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let prepare = read_frame(&mut input)?;
    if prepare.first() != Some(&1) || prepare.len() < 121 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut response = vec![1];
    response.extend_from_slice(&prepare[1..73]);
    output.write_all(&(response.len() as u32).to_le_bytes())?;
    output.write_all(&response)?;
    output.flush()?;
    let accept = read_frame(&mut input)?;
    if accept.first() != Some(&3) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    thread::sleep(Duration::from_secs(30));
    Ok(())
}
