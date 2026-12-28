//! lamco-rdp-tools: shared in-process library for the `rdpsee` and `rdpdo` binaries.
//!
//! The building-block modules (connection, session, gfx, capture, matching, ...)
//! are compiled into both tools. `rdpsee` observes a server; `rdpdo` drives an
//! authenticated session. Each tool is a thin binary that calls its app module's
//! `run_cli()`.

mod audio;
mod calibrate;
mod capture;
mod cert;
mod cli;
mod clipboard;
mod connection;
mod coords;
mod fingerprint;
mod gfx;
mod gfx_trace;
mod help;
mod input;
mod known_certs;
mod matching;
mod needle;
mod paths;
mod picture_compare;
mod picture_log;
mod pixel;
mod probe;
mod provision;
mod recorder;
mod report;
mod script;
mod session;
mod surface_log;
mod workdir;

pub mod rdpdo;
pub mod rdpsee;
