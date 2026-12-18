mod connectivity;
mod hotspot;
mod platform;

/// Pre-requisite module for `Connectivity`, `Hotspot` functionality.
pub mod prelude {
    pub use crate::connectivity::*;
    pub use crate::hotspot::providers::prelude::*;
    pub use crate::hotspot::*;
    pub use crate::platform::Config;
}

pub use crate::platform::WiFi;
