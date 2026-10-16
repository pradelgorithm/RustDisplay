//! Logical stream to USB endpoint mappings recovered from three native strategies.
//! Profile selection and stream meanings remain unresolved; no profile is implicit.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbRouting {
    /// OUT mapper 0x100213cfc.
    SingleOut,
    /// OUT mapper 0x100213ff8, table 0x10046020b.
    SeparateOut,
    /// OUT mapper 0x1002140ec.
    IndexedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("stream {stream:#04x} has no recovered {direction:?} endpoint for {routing:?}")]
pub struct UnmappedStream {
    pub routing: UsbRouting,
    pub direction: Direction,
    pub stream: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    In,
    Out,
}

impl UsbRouting {
    /// Returns an endpoint address, including its USB direction bit.
    /// This is not an IOKit pipe reference and performs no USB operation.
    pub fn endpoint(self, direction: Direction, stream: u8) -> Result<u8, UnmappedStream> {
        let address = match (direction, self, stream) {
            (Direction::In, _, 5) => Some(0x84),
            (Direction::In, _, _) => None,
            (Direction::Out, Self::SingleOut, 0 | 1 | 4 | 5) => Some(2),
            (Direction::Out, Self::SeparateOut, 0) => Some(8),
            (Direction::Out, Self::SeparateOut, 1) => Some(11),
            (Direction::Out, Self::SeparateOut, 4 | 5) => Some(2),
            (Direction::Out, Self::SeparateOut, 10) => Some(10),
            (Direction::Out, Self::SeparateOut, 11) => Some(12),
            (Direction::Out, Self::IndexedOut, 0 | 16) => Some(8),
            (Direction::Out, Self::IndexedOut, 4 | 5) => Some(2),
            (Direction::Out, Self::IndexedOut, 8 | 24) => Some(10),
            _ => None,
        };
        address.ok_or(UnmappedStream {
            routing: self,
            direction,
            stream,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_routing_strategies_preserve_gates_and_direction() {
        for (routing, entries) in [
            (UsbRouting::SingleOut, &[(0, 2), (1, 2), (4, 2), (5, 2)][..]),
            (
                UsbRouting::SeparateOut,
                &[(0, 8), (1, 11), (4, 2), (5, 2), (10, 10), (11, 12)][..],
            ),
            (
                UsbRouting::IndexedOut,
                &[(0, 8), (4, 2), (5, 2), (8, 10), (16, 8), (24, 10)][..],
            ),
        ] {
            for stream in 0..=255 {
                assert_eq!(
                    routing.endpoint(Direction::Out, stream).ok(),
                    entries
                        .iter()
                        .find(|(s, _)| *s == stream)
                        .map(|(_, endpoint)| *endpoint)
                );
                assert_eq!(
                    routing.endpoint(Direction::In, stream).ok(),
                    (stream == 5).then_some(0x84)
                );
            }
            let error = routing.endpoint(Direction::Out, 255).unwrap_err();
            assert_eq!(
                error,
                UnmappedStream {
                    routing,
                    direction: Direction::Out,
                    stream: 255
                }
            );
        }
    }
}
