//! SectorScope core.
//!
//! The core is deliberately conservative:
//! * raw media is opened read-only;
//! * surface scans never write to the source;
//! * filesystem repair is a separate, explicitly gated operation.
//!
//! The Linux backend is the first implemented backend.  The GUI and CLI are
//! thin front-ends over the same library so that a scan run from one can be
//! reproduced from the other.

pub mod carve;
pub mod device;
pub mod evidence;
pub mod ext4;
pub mod fat;
pub mod flash;
pub mod fs;
pub mod hex;
pub mod hfs;
pub mod history;
pub mod image;
pub mod impact;
pub mod ntfs;
pub mod partition;
pub mod progress;
pub mod relink;
pub mod report;
pub mod safety;
pub mod salvage;
pub mod scan;
pub mod smart;
pub mod space;
pub mod triage;
pub mod util;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPORT_SCHEMA: u32 = 1;
