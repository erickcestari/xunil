use xnuil_net::Connection;

/// Answers each line that says "hello" with "world", and ignores the others.
pub fn serve(connection: &mut Connection) {
    while let Some(end) = connection.received().iter().position(|&byte| byte == b'\n') {
        let is_hello = connection.received()[..end].trim_ascii() == b"hello";
        if is_hello && !connection.send(b"world\n") {
            // No room to answer now. The line stays for the next call.
            return;
        }
        connection.consume(end + 1);
    }
    // A line that fills the whole buffer never ends, and is not "hello".
    if connection.is_receive_full() {
        connection.consume(connection.received().len());
    }
    if connection.peer_closed() {
        connection.close();
    }
}
