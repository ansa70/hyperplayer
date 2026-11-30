//! Takes a sound card over from PipeWire or PulseAudio, the way they agreed on:
//! whoever owns the D-Bus name `org.freedesktop.ReserveDevice1.Audio<card>` has the card,
//! and hands it over when asked by someone with a higher priority.
//! <http://git.0pointer.net/reserve.git/tree/reserve.txt>

use std::{
    thread,
    time::{Duration, Instant},
};

use zbus::{
    blocking::{Connection, connection},
    fdo::{RequestNameFlags, RequestNameReply},
};

use super::Error;

/// Above PipeWire's (-20) and PulseAudio's (0).
const PRIORITY: i32 = 20;
/// How long the previous owner may take to let the card go.
const HAND_OVER: Duration = Duration::from_secs(1);

struct Reserved {
    device: String,
}

#[zbus::interface(name = "org.freedesktop.ReserveDevice1")]
impl Reserved {
    /// Others don't get the card while it plays; pausing frees it.
    fn request_release(&self, _priority: i32) -> bool {
        false
    }

    #[zbus(property)]
    fn priority(&self) -> i32 {
        PRIORITY
    }

    #[zbus(property)]
    fn application_name(&self) -> &str {
        "HyperPlayer"
    }

    #[zbus(property)]
    fn application_device_name(&self) -> &str {
        &self.device
    }
}

/// A card that's ours until this is dropped (closing the connection frees the name,
/// and the sound server takes the card back).
pub struct Reservation(Option<Connection>);

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            let _ = connection.close();
        }
    }
}

/// Reserves card number `card`. Without a session bus there's no sound server to ask
/// either, so that's no error.
pub fn reserve(card: i32, device: &str) -> Result<Reservation, Error> {
    let name = format!("org.freedesktop.ReserveDevice1.Audio{card}");
    let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");
    let object = Reserved {
        device: device.into(),
    };
    let connection = connection::Builder::session()
        .and_then(|b| b.serve_at(path.as_str(), object))
        .and_then(|b| b.build());
    let connection = match connection {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot reserve the sound card ({e}), trying without");
            return Ok(Reservation(None));
        }
    };
    let request = |flags| {
        matches!(
            connection.request_name_with_flags(name.as_str(), flags),
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner)
        )
    };
    if request(RequestNameFlags::DoNotQueue.into()) {
        return Ok(Reservation(Some(connection)));
    }
    let released = connection
        .call_method(
            Some(name.as_str()),
            path.as_str(),
            Some("org.freedesktop.ReserveDevice1"),
            "RequestRelease",
            &PRIORITY,
        )
        .and_then(|reply| reply.body().deserialize::<bool>());
    match released {
        Ok(true) => {}
        Ok(false) => return Err(Error::Busy),
        // Gone meanwhile, perhaps: the name is free then.
        Err(e) => eprintln!("asking for the sound card: {e}"),
    }
    // It has agreed, but may still be closing the card.
    let deadline = Instant::now() + HAND_OVER;
    while !request(RequestNameFlags::DoNotQueue | RequestNameFlags::ReplaceExisting) {
        if Instant::now() >= deadline {
            return Err(Error::Busy);
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(Reservation(Some(connection)))
}
