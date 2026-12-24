//! The download modes and the crawler each keep a table of tor's ExtendedErrors codes. The
//! crawler's decides retries; the download modes' explains errors. Nothing else ties them
//! together, so this test does: a code added to one and not the other would make a retry and
//! its explanation disagree.

#[test]
fn the_crawler_and_the_download_modes_agree_on_tor_s_error_codes() {
    let downloads: Vec<(u8, &str)> = onion_accelerator::config::TOR_SOCKS_REPLIES.to_vec();
    let crawler: Vec<(u8, &str)> = crawler::fetcher::TOR_SOCKS_REPLIES.to_vec();
    assert_eq!(downloads, crawler);
    assert_eq!(crawler.len(), 8);
}
