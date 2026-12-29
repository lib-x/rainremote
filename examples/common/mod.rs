use rainremote::{Endpoint, Error};

// The in-memory channel is synchronous. In a real event loop use advance(delta) on
// both endpoints and keep processing I/O even when the user has not answered.
pub fn exchange(a: &mut dyn Endpoint, b: &mut dyn Endpoint) -> Result<(), Error> {
    loop {
        let mut idle = true;
        while let Some(bytes) = a.next_chunk() {
            b.receive(&bytes)?;
            idle = false;
        }
        while let Some(bytes) = b.next_chunk() {
            a.receive(&bytes)?;
            idle = false;
        }
        if idle {
            return Ok(());
        }
    }
}
