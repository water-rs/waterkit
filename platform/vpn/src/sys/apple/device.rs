//! The provider's packet flow as the host's device.

use std::io;
use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSData, NSNumber};
use objc2_network_extension::NEPacketTunnelFlow;

use crate::host::Device;

/// `AF_INET` and `AF_INET6` (`sys/socket.h`), the protocol numbers
/// `writePackets:withProtocols:` takes.
const AF_INET: i32 = 2;
const AF_INET6: i32 = 30;

/// `NEPacketTunnelFlow`: packets the system routes into the tunnel arrive
/// through `readPacketsWithCompletionHandler:`, re-armed after each batch.
#[derive(Clone)]
pub struct FlowDevice {
    flow: Retained<NEPacketTunnelFlow>,
    packets: async_channel::Receiver<Vec<u8>>,
}

// SAFETY: `NEPacketTunnelFlow` is documented as callable from any thread;
// the provider reads and writes it from the host's workers.
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "NEPacketTunnelFlow is documented as usable from any thread; see SAFETY"
)]
unsafe impl Send for FlowDevice {}
// SAFETY: as above.
unsafe impl Sync for FlowDevice {}

impl std::fmt::Debug for FlowDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowDevice").finish_non_exhaustive()
    }
}

/// Reads one batch into `sender`, then reads the next, until the receiving
/// device is gone.
fn read(flow: &Retained<NEPacketTunnelFlow>, sender: async_channel::Sender<Vec<u8>>) {
    let next = Retained::clone(flow);
    let handler = RcBlock::new(
        move |packets: NonNull<NSArray<NSData>>, _protocols: NonNull<NSArray<NSNumber>>| {
            // SAFETY: the flow passes a valid array for the call's duration.
            let packets = unsafe { packets.as_ref() };
            for packet in packets {
                if sender.try_send(packet.to_vec()).is_err() {
                    return;
                }
            }
            read(&next, sender.clone());
        },
    );
    // SAFETY: the flow copies the block and calls it once.
    unsafe { flow.readPacketsWithCompletionHandler(&handler) };
}

impl FlowDevice {
    /// Starts reading `flow`; `queue` bounds the packets buffered between
    /// the flow and the host.
    pub fn new(flow: Retained<NEPacketTunnelFlow>, queue: usize) -> Self {
        let (sender, packets) = async_channel::bounded(queue);
        read(&flow, sender);
        Self { flow, packets }
    }
}

impl Device for FlowDevice {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let packet = self
            .packets
            .recv()
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let length = packet.len().min(buf.len());
        buf[..length].copy_from_slice(&packet[..length]);
        Ok(length)
    }

    async fn send(&self, packet: &[u8]) -> io::Result<()> {
        let family = match packet.first().map(|byte| byte >> 4) {
            Some(4) => AF_INET,
            Some(6) => AF_INET6,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not an IP packet",
                ));
            }
        };
        let packets = NSArray::from_retained_slice(&[NSData::with_bytes(packet)]);
        let protocols = NSArray::from_retained_slice(&[NSNumber::new_i32(family)]);
        // SAFETY: both arrays hold one element of the documented types.
        if unsafe { self.flow.writePackets_withProtocols(&packets, &protocols) } {
            Ok(())
        } else {
            Err(io::Error::other("NEPacketTunnelFlow refused the packet"))
        }
    }
}
