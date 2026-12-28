use super::protocol::{HEADER_SIZE, Protocol};
use crate::error::NanonisError;
use crate::types::NanonisValue;
use log::{debug, warn};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

pub mod atom_track;
pub mod auto_approach;
pub mod beam_defl;
pub mod bias;
pub mod bias_spectr;
pub mod bias_sweep;
pub mod cpd_comp;
pub mod current;
pub mod data_log;
pub mod dig_lines;
pub mod folme;
pub mod gen_pi_ctrl;
pub mod gen_swp;
pub mod hs_swp;
pub mod interf;
pub mod kelvin_ctrl;
pub mod laser;
pub mod lockin;
pub mod lockin_freq_swp;
pub mod marks;
pub mod motor;
pub mod mpass;
pub mod oc_sync;
pub mod oscilloscope;
pub mod pattern;
pub mod pi_ctrl;
pub mod piezo;
pub mod pll;
pub mod pll_freq_swp;
pub mod pll_signal_anlzr;
pub mod safe_tip;
pub mod scan;
pub mod script;
pub mod signal_chart;
pub mod signals;
pub mod spectrum_anlzr;
pub mod tcplog;
pub mod tip_recovery;
pub mod user_in;
pub mod user_out;
pub mod util;
pub mod z_ctrl;
pub mod z_spectr;

/// Connection configuration for the Nanonis TCP client.
///
/// Contains timeout settings for different phases of the TCP connection lifecycle.
/// All timeouts have sensible defaults but can be customized for specific network conditions.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use nanonis_rs::ConnectionConfig;
///
/// // Use default timeouts
/// let config = ConnectionConfig::default();
///
/// // Customize timeouts for slow network
/// let config = ConnectionConfig {
///     connect_timeout: Duration::from_secs(30),
///     read_timeout: Duration::from_secs(60),
///     write_timeout: Duration::from_secs(10),
/// };
/// ```
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// Timeout for establishing the initial TCP connection
    pub connect_timeout: Duration,
    /// Timeout for reading data from the Nanonis server
    pub read_timeout: Duration,
    /// Timeout for writing data to the Nanonis server
    pub write_timeout: Duration,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(5),
        }
    }
}

/// Builder for constructing [`NanonisClient`] instances with flexible configuration.
///
/// The builder pattern allows you to configure various aspects of the client
/// before establishing the connection. This is more ergonomic than having
/// multiple constructor variants.
///
/// # Examples
///
/// Basic usage:
/// ```no_run
/// use nanonis_rs::NanonisClient;
///
/// let client = NanonisClient::builder()
///     .address("127.0.0.1")
///     .port(6501)
///     .debug(true)
///     .build()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// With custom timeouts:
/// ```no_run
/// use std::time::Duration;
/// use nanonis_rs::NanonisClient;
///
/// let client = NanonisClient::builder()
///     .address("192.168.1.100")
///     .port(6501)
///     .connect_timeout(Duration::from_secs(30))
///     .read_timeout(Duration::from_secs(60))
///     .debug(false)
///     .build()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Default)]
pub struct NanonisClientBuilder {
    address: Option<String>,
    port: Option<u16>,
    config: ConnectionConfig,
    debug: bool,
    safe_tip_on_drop: bool,
}

impl NanonisClientBuilder {
    pub fn address(mut self, addr: &str) -> Self {
        self.address = Some(addr.to_string());
        self
    }

    pub fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Enable or disable debug logging
    pub fn debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    /// Set the full connection configuration
    pub fn config(mut self, config: ConnectionConfig) -> Self {
        self.config = config;
        self
    }

    /// Set connect timeout
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.config.connect_timeout = timeout;
        self
    }

    /// Set read timeout
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.config.read_timeout = timeout;
        self
    }

    /// Set write timeout
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.config.write_timeout = timeout;
        self
    }

    /// Enable automatic tip safety on client drop.
    ///
    /// When enabled, the client will automatically withdraw the Z-controller
    /// and move motors to a safe position when dropped. This is a safety feature
    /// to protect the tip if the program exits unexpectedly.
    ///
    /// **Warning**: This will move hardware on every client drop, including normal
    /// program termination. Only enable if you want this behavior.
    ///
    /// Default: `false` (disabled)
    pub fn safe_tip_on_drop(mut self, enabled: bool) -> Self {
        self.safe_tip_on_drop = enabled;
        self
    }

    /// Build the NanonisClient
    pub fn build(self) -> Result<NanonisClient, NanonisError> {
        let address = self
            .address
            .ok_or_else(|| NanonisError::Protocol("Address must be specified".to_string()))?;

        let port = self
            .port
            .ok_or_else(|| NanonisError::Protocol("Port must be specified".to_string()))?;

        let socket_addr: SocketAddr = format!("{address}:{port}")
            .parse()
            .map_err(|_| NanonisError::Protocol(format!("Invalid address: {address}")))?;

        debug!("Connecting to Nanonis at {address}");

        let stream = TcpStream::connect_timeout(&socket_addr, self.config.connect_timeout)
            .map_err(|e| {
                warn!("Failed to connect to {address}: {e}");
                NanonisError::from_io(e, format!("Failed to connect to {address}"))
            })?;
        configure_stream(&stream, &self.config)?;

        debug!("Successfully connected to Nanonis");

        Ok(NanonisClient {
            stream,
            address,
            port,
            debug: self.debug,
            config: self.config,
            safe_tip_on_drop: self.safe_tip_on_drop,
            poisoned: false,
        })
    }
}

/// How long Nanonis gets to listen on a port again after closing the old
/// connection to it. 5 ms was enough on a local demo, 0 ms never was.
const RELISTEN_PAUSE: Duration = Duration::from_millis(50);

/// Close a connection and wait, up to `limit`, until the server has too.
///
/// Returns whether the server closed its side.
fn close_and_wait(stream: &mut TcpStream, limit: Duration) -> bool {
    // An error here means the connection is gone already.
    if stream.shutdown(Shutdown::Write).is_err() {
        return true;
    }
    let start = Instant::now();
    let mut rest = [0u8; 4096];
    loop {
        let left = limit.saturating_sub(start.elapsed());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return false;
        }
        match stream.read(&mut rest) {
            Ok(0) => return true,
            Ok(_) => {} // a late reply to the command given up on
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        }
    }
}

/// Apply the timeouts, and send small requests right away instead of
/// letting the kernel collect them.
fn configure_stream(stream: &TcpStream, config: &ConnectionConfig) -> Result<(), NanonisError> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(config.read_timeout))?;
    stream.set_write_timeout(Some(config.write_timeout))?;
    Ok(())
}

/// High-level client for communicating with Nanonis SPM systems via TCP.
///
/// `NanonisClient` provides a type-safe, Rust-friendly interface to the Nanonis
/// TCP protocol. It handles connection management, protocol serialization/deserialization,
/// and provides convenient methods for common operations like reading signals,
/// controlling bias voltage, and managing the scanning probe.
///
/// # Connection Management
///
/// The client maintains a persistent TCP connection to the Nanonis server.
/// If an I/O error occurs during a command, or the server answers with a
/// response for a different command, the client is **poisoned** to prevent
/// desynchronized reads on a corrupted stream. Call
/// [`reconnect()`](Self::reconnect) to re-establish the connection, or check
/// [`is_poisoned()`](Self::is_poisoned) to inspect the state.
///
/// # Protocol Support
///
/// Supports the standard Nanonis TCP command set including:
/// - Signal reading (`Signals.ValsGet`, `Signals.NamesGet`)
/// - Bias control (`Bias.Set`, `Bias.Get`)
/// - Position control (`FolMe.XYPosSet`, `FolMe.XYPosGet`)
/// - Motor control (`Motor.*` commands)
/// - Auto-approach (`AutoApproach.*` commands)
///
/// # Examples
///
/// Basic usage:
/// ```no_run
/// use nanonis_rs::NanonisClient;
///
/// let mut client = NanonisClient::new("127.0.0.1", 6501)?;
///
/// // Read signal names
/// let signals = client.signal_names_get()?;
///
/// // Set bias voltage
/// client.bias_set(1.0)?;
///
/// // Read signal values
/// let values = client.signals_vals_get(vec![0, 1, 2], true)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// With builder pattern:
/// ```no_run
/// use std::time::Duration;
/// use nanonis_rs::NanonisClient;
///
/// let mut client = NanonisClient::builder()
///     .address("192.168.1.100")
///     .port(6501)
///     .debug(true)
///     .connect_timeout(Duration::from_secs(30))
///     .build()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct NanonisClient {
    stream: TcpStream,
    address: String,
    port: u16,
    debug: bool,
    config: ConnectionConfig,
    safe_tip_on_drop: bool,
    poisoned: bool,
}

impl NanonisClient {
    /// Create a new client with default configuration.
    ///
    /// This is the most convenient way to create a client for basic usage.
    /// Uses default timeouts and disables debug logging.
    ///
    /// # Arguments
    /// * `addr` - Server address (e.g., "127.0.0.1")
    /// * `port` - Server port (e.g., 6501)
    ///
    /// # Returns
    /// A connected `NanonisClient` ready for use.
    ///
    /// # Errors
    /// Returns `NanonisError` if:
    /// - The address format is invalid
    /// - Connection to the server fails
    /// - Connection times out
    ///
    /// # Examples
    /// ```no_run
    /// use nanonis_rs::NanonisClient;
    ///
    /// let client = NanonisClient::new("127.0.0.1", 6501)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn new(addr: &str, port: u16) -> Result<Self, NanonisError> {
        Self::builder().address(addr).port(port).build()
    }

    /// Create a builder for flexible configuration.
    ///
    /// Use this when you need to customize timeouts, enable debug logging,
    /// or other advanced configuration options.
    ///
    /// # Returns
    /// A `NanonisClientBuilder` with default settings that can be customized.
    ///
    /// # Examples
    /// ```no_run
    /// use std::time::Duration;
    /// use nanonis_rs::NanonisClient;
    ///
    /// let client = NanonisClient::builder()
    ///     .address("192.168.1.100")
    ///     .port(6501)
    ///     .debug(true)
    ///     .connect_timeout(Duration::from_secs(30))
    ///     .build()?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn builder() -> NanonisClientBuilder {
        NanonisClientBuilder::default()
    }

    /// Create a new client with custom configuration (legacy method).
    ///
    /// **Deprecated**: Use [`NanonisClient::builder()`] instead for more flexibility.
    ///
    /// # Arguments
    /// * `addr` - Server address in format "host:port"
    /// * `config` - Connection configuration with custom timeouts
    #[deprecated(since = "0.2.0", note = "Use NanonisClient::builder() instead")]
    pub fn with_config(addr: &str, config: ConnectionConfig) -> Result<Self, NanonisError> {
        let (host, port_str) = addr.rsplit_once(':').ok_or_else(|| {
            NanonisError::Protocol(format!(
                "Invalid address format '{addr}': expected 'host:port'"
            ))
        })?;
        let port: u16 = port_str
            .parse()
            .map_err(|_| NanonisError::Protocol(format!("Invalid port in address '{addr}'")))?;
        Self::builder()
            .address(host)
            .port(port)
            .config(config)
            .build()
    }

    /// Enable or disable debug output
    pub fn set_debug(&mut self, debug: bool) {
        self.debug = debug;
    }

    /// Get the current connection configuration
    pub fn config(&self) -> &ConnectionConfig {
        &self.config
    }

    /// Returns `true` if the connection has been poisoned by an I/O error or
    /// a mismatched response header.
    ///
    /// After a failed read or write, or a response for a different command,
    /// the TCP stream may be in a desynchronized
    /// state where subsequent commands would parse garbage data. The client
    /// refuses further commands until [`reconnect()`](Self::reconnect) is called.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Re-establish the TCP connection using the original address and configuration.
    ///
    /// This closes the old stream, connects a new one, and clears the poisoned flag.
    /// Nanonis serves one client per port and takes the next one only once it is done
    /// with the last, so this waits for it to close the old connection: right away when
    /// idle, after the running command otherwise, and at most the connect timeout. Past
    /// that it connects anyway, and the next command can fail if Nanonis is still busy.
    ///
    /// Use this after an I/O or framing error has poisoned the client, or when the Nanonis
    /// application has been restarted.
    pub fn reconnect(&mut self) -> Result<(), NanonisError> {
        let socket_addr: SocketAddr = format!("{}:{}", self.address, self.port)
            .parse()
            .map_err(|_| NanonisError::Protocol(format!("Invalid address: {}", self.address)))?;

        debug!("Reconnecting to Nanonis at {}:{}", self.address, self.port);

        // The old stream is of no use from here on, even if connecting fails.
        self.poisoned = true;
        if !close_and_wait(&mut self.stream, self.config.connect_timeout) {
            warn!("Nanonis has not closed the old connection, connecting anyway");
        }
        std::thread::sleep(RELISTEN_PAUSE);

        let stream = TcpStream::connect_timeout(&socket_addr, self.config.connect_timeout)
            .map_err(|e| {
                warn!("Failed to reconnect to {}:{}: {e}", self.address, self.port);
                NanonisError::from_io(
                    e,
                    format!("Failed to reconnect to {}:{}", self.address, self.port),
                )
            })?;

        configure_stream(&stream, &self.config)?;

        self.stream = stream;
        self.poisoned = false;

        debug!("Successfully reconnected to Nanonis");
        Ok(())
    }

    /// Send a quick command with minimal response handling.
    ///
    /// This is a low-level method for sending custom commands that don't fit
    /// the standard method patterns. Most users should use the specific
    /// command methods instead.
    pub fn quick_send(
        &mut self,
        command: &str,
        args: Vec<NanonisValue>,
        argument_types: Vec<&str>,
        return_types: Vec<&str>,
    ) -> Result<Vec<NanonisValue>, NanonisError> {
        debug!("Return types: {:?}", return_types);
        let response_body = self.quick_send_raw(command, args, argument_types)?;

        // Parse response with error checking
        debug!("Parsing response with types: {:?}", return_types);
        let result = Protocol::parse_response_with_error_check(&response_body, &return_types)
            .map_err(|e| {
                debug!("Failed to parse response: {}", e);
                e
            })?;

        // Validate that the parsed result has the expected number of values.
        // parse_response should always produce exactly one value per type descriptor,
        // but this guard prevents panics in callers if there's ever a mismatch.
        if result.len() < return_types.len() {
            return Err(NanonisError::Protocol(format!(
                "{command}: expected {} return values, got {}",
                return_types.len(),
                result.len()
            )));
        }

        debug!("=== COMMAND SUCCESS: {} ===", command);
        debug!("Parsed result: {:?}", result);

        Ok(result)
    }

    /// Send a command and return the raw, unparsed response body.
    ///
    /// This is the lower half of [`quick_send`](Self::quick_send): it serializes and sends the
    /// command, then reads the full response body **without** applying a
    /// return-type format string. Useful for commands whose reply layout
    /// varies across Nanonis firmware versions (e.g. `Scan.PropsGet`), where
    /// the caller needs to parse the body defensively.
    pub fn quick_send_raw(
        &mut self,
        command: &str,
        args: Vec<NanonisValue>,
        argument_types: Vec<&str>,
    ) -> Result<Vec<u8>, NanonisError> {
        // Refuse commands on a poisoned connection to prevent desynchronized reads
        if self.poisoned {
            return Err(NanonisError::Io {
                source: std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "connection poisoned after a previous I/O or framing error",
                ),
                context: format!(
                    "Cannot send '{command}': call reconnect() to re-establish the connection"
                ),
            });
        }

        debug!("=== COMMAND START: {} ===", command);
        debug!("Arguments: {:?}", args);
        debug!("Argument types: {:?}", argument_types);

        // Serialize arguments
        let mut body = Vec::new();
        for (arg, arg_type) in args.iter().zip(argument_types.iter()) {
            debug!("Serializing {:?} as {}", arg, arg_type);
            Protocol::serialize_value(arg, arg_type, &mut body)?;
        }

        // Create command header
        let header = Protocol::create_command_header(command, body.len() as u32);

        debug!("Header size: {}, Body size: {}", header.len(), body.len());
        debug!("Full header bytes: {:02x?}", header);
        debug!(
            "Command in header: {:?}",
            String::from_utf8_lossy(&header[0..32]).trim_end_matches('\0')
        );
        debug!(
            "Body size in header: {}",
            u32::from_be_bytes([header[32], header[33], header[34], header[35]])
        );

        if !body.is_empty() {
            debug!("Body bytes: {:02x?}", body);
        }

        // Header and body go out in one write, so that Nagle's algorithm
        // never holds the body back until the header is acknowledged.
        let mut request = header;
        request.extend_from_slice(&body);

        let response = self.exchange(command, &request);
        if let Err(e) = &response {
            debug!("Exchange failed, poisoning the connection: {}", e);
            self.poisoned = true;
        }
        response
    }

    /// Send a command whose reply the server holds back for up to `wait`.
    ///
    /// The read timeout is extended by `wait` for this one command. With the
    /// configured timeout alone, a wait longer than it would fail on the
    /// client side and poison the connection while the server is still
    /// doing what it was asked to.
    pub(crate) fn quick_send_waiting(
        &mut self,
        wait: Duration,
        command: &str,
        args: Vec<NanonisValue>,
        argument_types: Vec<&str>,
        return_types: Vec<&str>,
    ) -> Result<Vec<NanonisValue>, NanonisError> {
        let read_timeout = self.config.read_timeout;
        self.stream
            .set_read_timeout(Some(read_timeout.saturating_add(wait)))?;
        let result = self.quick_send(command, args, argument_types, return_types);
        let restored = self.stream.set_read_timeout(Some(read_timeout));

        let values = result?;
        restored?;
        Ok(values)
    }

    /// Write a request and read the reply to it.
    ///
    /// Any failure in here leaves the stream partially written, partially
    /// read or out of step, so the caller poisons the connection on `Err`.
    fn exchange(&mut self, command: &str, request: &[u8]) -> Result<Vec<u8>, NanonisError> {
        debug!("Sending request ({} bytes)...", request.len());
        self.stream
            .write_all(request)
            .map_err(|e| NanonisError::from_io(e, "Writing command"))?;

        debug!("Reading response header ({} bytes)...", HEADER_SIZE);
        let response_header = Protocol::read_exact_bytes::<HEADER_SIZE>(&mut self.stream)?;
        debug!("Response header received: {:02x?}", response_header);

        // A response for a different command means the stream is out of
        // step, and its body size cannot be trusted to drain it.
        let body_size = Protocol::validate_response_header(&response_header, command)?;
        debug!("Expected response body size: {}", body_size);

        Protocol::read_variable_bytes(&mut self.stream, body_size as usize)
    }
}

impl Drop for NanonisClient {
    fn drop(&mut self) {
        if self.safe_tip_on_drop {
            if self.poisoned {
                // A poisoned connection has a desynchronized TCP stream.
                // Sending commands on it could be interpreted as garbage by
                // the server, potentially triggering unintended hardware
                // actions. Skip safety commands and rely on the hardware's
                // own safe-tip protection instead.
                warn!(
                    "Skipping safe-tip-on-drop: connection is poisoned \
                     (rely on Nanonis safe-tip hardware protection)"
                );
                return;
            }
            use motor::{MotorDirection, MotorGroup};
            let _ = self.z_ctrl_withdraw(false, Duration::from_secs(2));
            let _ = self.motor_start_move(MotorDirection::ZMinus, 15u16, MotorGroup::Group1, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    /// A client on a loopback server that answers one request, `delay` after
    /// it came in, with a response header for `reply_command` and the body.
    fn client_with_reply(
        reply_command: &'static str,
        reply_body: Vec<u8>,
        delay: Duration,
        read_timeout: Duration,
    ) -> NanonisClient {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut header = [0u8; HEADER_SIZE];
            sock.read_exact(&mut header).unwrap();
            thread::sleep(delay);
            let reply = Protocol::create_command_header(reply_command, reply_body.len() as u32);
            sock.write_all(&reply).unwrap();
            sock.write_all(&reply_body).unwrap();
            // Hold the socket open until the client is done with it.
            let mut sink = Vec::new();
            let _ = sock.read_to_end(&mut sink);
        });
        NanonisClient::builder()
            .address("127.0.0.1")
            .port(port)
            .read_timeout(read_timeout)
            .build()
            .unwrap()
    }

    const NO_DELAY: Duration = Duration::ZERO;
    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn command_mismatch_poisons_connection() {
        let mut client = client_with_reply("Scan.Start", vec![0u8; 8], NO_DELAY, LONG);

        let err = client
            .quick_send_raw("Bias.Get", vec![], vec![])
            .unwrap_err();
        assert!(err.is_protocol(), "expected Protocol, got {err:?}");
        assert!(client.is_poisoned());

        let err = client
            .quick_send_raw("Bias.Get", vec![], vec![])
            .unwrap_err();
        assert!(err.is_io(), "expected refusal, got {err:?}");
    }

    #[test]
    fn matching_response_leaves_connection_healthy() {
        let mut client = client_with_reply("Bias.Get", vec![0u8; 8], NO_DELAY, LONG);

        let body = client.quick_send_raw("Bias.Get", vec![], vec![]).unwrap();
        assert_eq!(body.len(), 8);
        assert!(!client.is_poisoned());
    }

    #[test]
    fn waiting_command_outlives_the_read_timeout() {
        let read_timeout = Duration::from_millis(50);
        let mut client = client_with_reply(
            "ZCtrl.Withdraw",
            vec![0u8; 8],
            Duration::from_millis(200),
            read_timeout,
        );
        client
            .z_ctrl_withdraw(true, Duration::from_secs(5))
            .unwrap();
        assert!(!client.is_poisoned());
        assert_eq!(client.stream.read_timeout().unwrap(), Some(read_timeout));
    }

    fn sized(text: &str) -> Vec<u8> {
        [&(text.len() as u32).to_be_bytes(), text.as_bytes()].concat()
    }

    #[test]
    fn sweep_start_returns_its_rows() {
        let mut body = Vec::new();
        body.extend(8u32.to_be_bytes()); // channel names size
        body.extend(1u32.to_be_bytes()); // one channel
        body.extend(sized("Bias"));
        body.extend(2u32.to_be_bytes()); // rows
        body.extend(3u32.to_be_bytes()); // columns
        for value in 0..6u8 {
            body.extend(f32::from(value).to_be_bytes());
        }
        body.extend([0u8; 8]);
        let mut client = client_with_reply("BiasSwp.Start", body, NO_DELAY, LONG);
        let (names, data) = client.bias_sweep_start(true, true, 0, "", false).unwrap();
        assert_eq!(names, ["Bias"]);
        assert_eq!(data, [[0.0, 1.0, 2.0], [3.0, 4.0, 5.0]]);
    }

    #[test]
    fn version_get_reads_both_strings() {
        let mut body = [sized("Nanonis SPM Control Software"), sized("Generic 5")].concat();
        body.extend(11798u32.to_be_bytes());
        body.extend(11797u32.to_be_bytes());
        body.extend([0u8; 8]);
        let mut client = client_with_reply("Util.VersionGet", body, NO_DELAY, LONG);
        let version = client.util_version_get().unwrap();
        assert_eq!(version.version, "Generic 5");
        assert_eq!(version.rt_engine_release, 11797);
    }

    /// A server like Nanonis: it listens again only once it is done with the
    /// client it has.
    #[test]
    fn reconnect_waits_for_the_server_to_let_go() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut old, _) = listener.accept().unwrap();
            drop(listener);
            old.read_to_end(&mut Vec::new()).unwrap();
            thread::sleep(Duration::from_millis(200)); // the running command
            let listener = TcpListener::bind(addr).unwrap();
            drop(old);
            let (mut new, _) = listener.accept().unwrap();
            new.read_exact(&mut [0u8; HEADER_SIZE]).unwrap();
            let reply = Protocol::create_command_header("Bias.Get", 12);
            new.write_all(&reply).unwrap();
            new.write_all(&[0u8; 12]).unwrap();
            let _ = new.read_to_end(&mut Vec::new());
        });
        let mut client = NanonisClient::new("127.0.0.1", addr.port()).unwrap();
        client.reconnect().unwrap();
        assert_eq!(client.bias_get().unwrap(), 0.0);
    }

    #[test]
    fn pll_gain_get_reports_a_server_error() {
        let mut body = vec![0u8; 12];
        body.extend(1u32.to_be_bytes());
        body.extend(sized("Module not available"));
        let mut client = client_with_reply("PLL.AmpCtrlGainGet", body, NO_DELAY, LONG);
        let err = client.pll_amp_ctrl_gain_get(99).unwrap_err();
        assert!(err.is_server_error(), "expected Server, got {err:?}");
    }

    #[test]
    fn mls_segments_read_arrays_in_a_row() {
        let mut body = 2u32.to_be_bytes().to_vec();
        for value in [-1.0f32, 0.0, 0.0, 1.0, 0.1, 0.1, 0.2, 0.2, 0.3, 0.3] {
            body.extend(value.to_be_bytes());
        }
        for value in [64u32, 32, 0, 1, 0, 0] {
            body.extend(value.to_be_bytes());
        }
        let mut client = client_with_reply("BiasSpectr.MLSValsGet", body, NO_DELAY, LONG);
        let segments = client.bias_spectr_mls_vals_get().unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!((segments[1].bias_start, segments[1].bias_end), (0.0, 1.0));
        assert_eq!((segments[1].steps, segments[1].lockin_run), (32, true));
    }

    /// Fields a method does not read must not be taken for an error status.
    #[test]
    fn leftover_reply_fields_are_not_an_error_status() {
        let mut body = Vec::new();
        for value in [1.5f32, 0.01, 150.0] {
            body.extend_from_slice(&value.to_be_bytes());
        }
        body.extend_from_slice(&[0u8; 8]);
        let mut client = client_with_reply("Osci.Unread", body, NO_DELAY, LONG);
        let values = client.quick_send("Osci.Unread", vec![], vec![], vec!["f", "f"]);
        assert_eq!(values.unwrap().len(), 2);
    }
}
