//! A scale set client through the fake console to the fake GitHub, with real sockets and the real clients between.
#![allow(dead_code)]

pub mod recorder;

pub use cf_harness::*;
use std::time::Duration;

use cf_ghapp::Http;
use cf_scaleset::{MessageSession, ScaleSet, ScaleSetClient};

/// A scale set on `cf-2g` with an open session.
pub async fn with_session(h: &Harness) -> (ScaleSet, MessageSession) {
    let set = h
        .client
        .ensure_scale_set("mac-a--cf-2g", &labels(&["self-hosted", "cf-2g"]))
        .await
        .expect("scale set");
    let session = h.client.open_session(set.id).await.expect("session");
    (set, session)
}

/// The scale set client of `machine` for [`REPO`], signing with the test key.
pub fn keyed(h: &Harness, machine: &str) -> ScaleSetClient {
    let http = Http::new(Duration::from_secs(10), fast());
    let tokens = key_tokens(&h.fake, http.clone(), h.clock.clone());
    let app = key_app(&h.fake, &tokens, http);
    ScaleSetClient::with_key(
        app,
        tokens,
        machine,
        1,
        REPO,
        &format!("https://github.com/{REPO}"),
        Duration::from_secs(10),
    )
    .with_ticks(h.clock.clone())
}
