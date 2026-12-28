use crate::error::NanonisError;
use crate::signals::SignalFrame;
use crate::tcplog::TCPLogStatus;
use byteorder::{BigEndian, ReadBytesExt};
use std::io::{Cursor, Read};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Simple TCP Logger Stream - connects to data stream only, no control
pub struct TCPLoggerStream {
    stream: TcpStream,
    buffer: Vec<u8>,
}

/// What [`TCPLoggerStream::spawn_background_reader`] hands back: the frame
/// channel and the reader thread's handle.
pub type BackgroundReader = (
    mpsc::Receiver<SignalFrame>,
    JoinHandle<Result<(), NanonisError>>,
);

impl TCPLoggerStream {
    /// Connect to TCP Logger data stream only
    ///
    /// Creates a simple connection to the TCP data stream without any control operations.
    /// All control (start/stop/configure) should be handled externally.
    ///
    /// # Arguments
    /// * `addr` - Server address (e.g., "127.0.0.1")
    /// * `stream_port` - TCP Logger data stream port (typically 6590)
    ///
    /// # Returns
    /// Connected `TCPLoggerStream` ready to read data frames.
    pub fn new(addr: &str, stream_port: u16) -> Result<Self, NanonisError> {
        let socket_addr: SocketAddr = format!("{addr}:{stream_port}")
            .parse()
            .map_err(|_| NanonisError::Protocol(format!("Invalid address: {addr}")))?;

        let connect_timeout = Duration::from_secs(10);
        let stream = TcpStream::connect_timeout(&socket_addr, connect_timeout).map_err(|e| {
            NanonisError::from_io(
                e,
                format!("Failed to connect to TCP stream at {socket_addr}"),
            )
        })?;

        // Set read timeout for continuous reading
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| NanonisError::Io {
                source: e,
                context: "Setting TCP stream read timeout".to_string(),
            })?;

        Ok(Self {
            stream,
            buffer: Vec::with_capacity(1024),
        })
    }

    /// Spawn background reader thread.
    ///
    /// Creates a named background thread that continuously reads TCP Logger
    /// data frames and sends them through a channel. Returns both the
    /// receiver and a `JoinHandle` so the caller can detect *why* the
    /// thread exited (clean shutdown vs. I/O error).
    ///
    /// The thread exits when:
    /// - The receiver is dropped (clean shutdown, returns `Ok(())`)
    /// - A `read_frame` call fails (returns `Err(NanonisError)`)
    ///
    /// # Errors
    ///
    /// Returns an error if the OS refuses to spawn the thread.
    pub fn spawn_background_reader(mut self) -> Result<BackgroundReader, NanonisError> {
        let (sender, receiver) = mpsc::channel();

        let handle = thread::Builder::new()
            .name("tcp-logger-reader".into())
            .spawn(move || {
                loop {
                    match self.read_frame() {
                        Ok(frame) => {
                            if sender.send(frame).is_err() {
                                return Ok(()); // receiver dropped, clean shutdown
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            })
            .map_err(|e| NanonisError::Io {
                source: e,
                context: "spawning tcp-logger-reader thread".to_string(),
            })?;

        Ok((receiver, handle))
    }

    /// Read a single data frame from the stream.
    ///
    /// Automatically skips the initial metadata frame (counter == 0) that
    /// the Nanonis TCP logger sends when first started. This frame contains
    /// signal index information rather than measurement data and is not
    /// useful to callers.
    ///
    /// # Returns
    /// A `SignalFrame` containing the frame counter and channel data.
    ///
    /// # Frame Format
    /// Each frame is 18 bytes header + (num_channels * 4) bytes of f32 data.
    ///
    /// # Errors
    /// A stalled read is [`NanonisError::Timeout`], any other read failure
    /// [`NanonisError::Io`]. Either can strike in the middle of a frame, and
    /// the stream does not resynchronize: after an error, open a new
    /// `TCPLoggerStream` instead of reading on.
    pub fn read_frame(&mut self) -> Result<SignalFrame, NanonisError> {
        loop {
            let frame = self.read_frame_raw()?;
            // The first frame after logger start has counter == 0 and carries
            // signal index metadata, not measurement data. Skip it.
            if frame.counter == 0 {
                continue;
            }
            return Ok(frame);
        }
    }

    /// Read a single raw frame from the stream without filtering.
    ///
    /// Unlike [`read_frame`](Self::read_frame), this returns every frame including the
    /// counter-0 metadata frame. Use this only if you need to inspect
    /// the signal index metadata.
    pub fn read_frame_raw(&mut self) -> Result<SignalFrame, NanonisError> {
        // First read header to determine frame size
        let header_size = 18;
        self.buffer.resize(header_size, 0);

        // Read header into buffer
        self.stream
            .read_exact(&mut self.buffer[..header_size])
            .map_err(|e| NanonisError::from_io(e, "Reading TCP Logger frame header"))?;

        // Parse header from buffer
        let mut cursor = Cursor::new(&self.buffer[..header_size]);
        let num_channels = cursor.read_u32::<BigEndian>()?;
        let _oversampling = cursor.read_f32::<BigEndian>()?;
        let counter = cursor.read_u64::<BigEndian>()?;
        let state_val = cursor.read_u16::<BigEndian>()?;
        let _state = TCPLogStatus::try_from(state_val as i32)?;

        // More channels than the logger has means the stream is out of step.
        // Without the check a garbage count asks for a buffer of up to 16 GB.
        if num_channels > u32::from(crate::MAX_TCP_CHANNEL) + 1 {
            return Err(NanonisError::Protocol(format!(
                "TCP Logger frame claims {num_channels} channels"
            )));
        }
        let data_size = num_channels as usize * size_of::<f32>();
        self.buffer.resize(data_size, 0);

        self.stream
            .read_exact(&mut self.buffer[..data_size])
            .map_err(|e| NanonisError::from_io(e, "Reading TCP Logger frame data"))?;

        // Parse data values from buffer
        let mut cursor = Cursor::new(&self.buffer[..data_size]);
        let mut data = Vec::with_capacity(num_channels as usize);
        for _ in 0..num_channels {
            data.push(cursor.read_f32::<BigEndian>()?);
        }

        Ok(SignalFrame { counter, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Connect to a loopback listener. The returned peer socket is kept
    /// alive by the caller so the stream stays open but silent.
    fn silent_stream(read_timeout: Duration) -> (TCPLoggerStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(read_timeout)).unwrap();
        let logger = TCPLoggerStream {
            stream,
            buffer: Vec::with_capacity(1024),
        };
        (logger, peer)
    }

    #[test]
    fn read_stall_is_timeout() {
        let (mut logger, _peer) = silent_stream(Duration::from_millis(50));
        let err = logger.read_frame_raw().unwrap_err();
        assert!(
            matches!(err, NanonisError::Timeout(ref ctx) if ctx.contains("frame header")),
            "expected Timeout, got {err:?}"
        );
    }

    #[test]
    fn garbage_channel_count_is_protocol() {
        let (mut logger, mut peer) = silent_stream(Duration::from_secs(5));
        let mut header = [0u8; 18];
        header[..4].copy_from_slice(&u32::MAX.to_be_bytes());
        std::io::Write::write_all(&mut peer, &header).unwrap();
        let err = logger.read_frame_raw().unwrap_err();
        assert!(err.is_protocol(), "expected Protocol, got {err:?}");
    }

    #[test]
    fn closed_stream_is_io() {
        let (mut logger, peer) = silent_stream(Duration::from_secs(5));
        drop(peer);
        let err = logger.read_frame_raw().unwrap_err();
        assert!(err.is_io(), "expected Io, got {err:?}");
    }
}
