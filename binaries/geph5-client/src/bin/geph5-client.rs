use std::{
    io::{self, Read, Write, stdin, stdout},
    path::PathBuf,
};

use anyhow::Context;
use bytes::Bytes;
use clap::Parser;
use geph5_client::{Client, Config};

/// Run the Geph5 client.
#[derive(Parser)]
struct CliArgs {
    /// path to a YAML-based config file
    #[arg(short, long)]
    config: PathBuf,

    #[arg(long)]
    /// Use stdin/stdout as a VPN interface with 16-bit big-endian length prefixes
    stdio_vpn: bool,

    #[arg(long)]
    /// Wire an already-open platform-VPN file descriptor into the daemon.
    /// The fd is taken over by the daemon (do not close it on the caller side).
    #[cfg(unix)]
    vpn_fd: Option<i32>,
}

fn main() -> anyhow::Result<()> {
    let args = CliArgs::parse();
    #[cfg(unix)]
    let vpn_fd = args
        .vpn_fd
        .map(|fd| {
            use std::os::fd::{FromRawFd, OwnedFd};
            // The CLI receives a number from argv. Ask the kernel for an owned
            // descriptor before any runtime threads start or config files open.
            let owned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
            if owned < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fcntl returned a new descriptor exclusively owned by this process.
            Ok(unsafe { OwnedFd::from_raw_fd(owned) })
        })
        .transpose()
        .context("invalid inherited VPN descriptor")?;
    scopeguard::defer! { geph5_client::logging::shutdown_logging(); }
    ctrlc::set_handler(|| {
        geph5_client::logging::shutdown_logging();
        std::process::exit(0);
    })
    .context("could not install termination handler")?;
    let config: serde_json::Value = serde_saphyr::from_slice(&std::fs::read(args.config)?)?;
    let config: Config = serde_json::from_value(config)?;
    #[cfg(unix)]
    let client = Client::start_with_vpn_fd(config, vpn_fd);
    #[cfg(not(unix))]
    let client = Client::start(config);

    if args.stdio_vpn {
        // Run the stdio VPN interface
        run_stdio_vpn(client.clone())?;
    }

    geph5_rt::block_on(client.wait_until_dead())?;
    Ok(())
}

/// Run the stdio VPN interface where packets are read from stdin and written to stdout,
/// each prefixed with a 16-bit big-endian length.
fn run_stdio_vpn(client: Client) -> anyhow::Result<()> {
    // Spawn a thread for reading from stdin and sending to VPN
    let client_clone = client.clone();
    std::thread::spawn(move || -> anyhow::Result<()> {
        let mut stdin = stdin().lock();
        let mut length_buf = [0u8; 2];
        loop {
            // Read the 16-bit big-endian length prefix
            match stdin.read_exact(&mut length_buf) {
                Ok(_) => {
                    // Convert big-endian length to usize
                    let length = u16::from_be_bytes(length_buf) as usize;

                    // Read the packet data
                    let mut packet_buf = vec![0u8; length];
                    stdin.read_exact(&mut packet_buf)?;

                    // Send the packet to the VPN
                    geph5_rt::block_on(client_clone.send_vpn_packet(Bytes::from(packet_buf)))?;
                }
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    // End of input stream
                    break;
                }
                Err(e) => {
                    return Err(e).context("Error reading from stdin");
                }
            }
        }
        Ok(())
    });

    // Spawn a thread for receiving from VPN and writing to stdout
    std::thread::spawn(move || -> anyhow::Result<()> {
        let mut stdout = stdout().lock();
        loop {
            // Receive a packet from the VPN
            let packet = geph5_rt::block_on(client.recv_vpn_packet())?;

            // Get the length as a 16-bit value, capping at u16::MAX if larger
            let length = std::cmp::min(packet.len(), u16::MAX as usize) as u16;

            // Write the 16-bit big-endian length prefix
            stdout.write_all(&length.to_be_bytes())?;

            // Write the packet data
            stdout.write_all(&packet)?;
            stdout.flush()?;
        }
    });

    Ok(())
}
