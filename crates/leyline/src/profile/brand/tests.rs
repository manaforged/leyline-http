use super::*;

#[test]
fn chrome_brand_has_no_overlay() {
    let ua = "Mozilla/5.0 ...";
    assert!(
        ChromiumBrand::Chrome
            .overlay(147, Platform::Windows, ua)
            .unwrap()
            .is_none()
    );
}

#[test]
fn edge_overlay_populates_ua_and_headers() {
    let ua = "Mozilla/5.0 ... Chrome/147.0.0.0 Safari/537.36";
    let o = ChromiumBrand::Edge
        .overlay(147, Platform::Windows, ua)
        .unwrap()
        .unwrap();
    assert!(
        o.user_agent.ends_with(" Edg/147.0.0.0"),
        "Edge UA must end with reduced Edg/{{major}}.0.0.0: {}",
        o.user_agent
    );
    assert!(o.sec_ch_ua.contains(r#""Microsoft Edge";v="147""#));
}

#[test]
fn opera_overlay_matches_live_capture() {
    let ua = "Mozilla/5.0 ... Chrome/145.0.0.0 Safari/537.36";
    let o = ChromiumBrand::Opera
        .overlay(145, Platform::Windows, ua)
        .unwrap()
        .unwrap();
    assert!(o.user_agent.ends_with(" OPR/129.0.0.0"));
    assert_eq!(
        o.sec_ch_ua,
        r#""Not:A-Brand";v="99", "Opera";v="129", "Chromium";v="145""#
    );
}

#[test]
fn edge_overlay_on_desktop_ok_for_all_three_platforms() {
    for p in [Platform::Windows, Platform::MacOS, Platform::Linux] {
        ChromiumBrand::Edge
            .overlay(147, p, "ua")
            .expect("expected Ok");
    }
}

#[test]
fn edge_overlay_on_mobile_errors() {
    for p in [Platform::Android, Platform::IOS] {
        let err = ChromiumBrand::Edge.overlay(147, p, "ua").unwrap_err();
        assert!(matches!(err, BrandOverlayError::Unverified { .. }));
    }
}

#[test]
fn opera_overlay_only_accepts_verified_anchors() {
    let row = brand_row(ChromiumBrand::Opera).expect("Opera brand row");
    let mut anchors: Vec<u32> = row
        .versions
        .iter()
        .map(|(k, _)| k.parse().expect("Chromium major"))
        .collect();
    anchors.sort_unstable();
    for chromium in &anchors {
        let expected_opera =
            version_major(row.builds(&chromium.to_string()).expect("anchor builds")[0])
                .expect("Opera major");
        let o = ChromiumBrand::Opera
            .overlay(*chromium, Platform::Windows, "ua")
            .unwrap()
            .unwrap();
        assert!(
            o.user_agent
                .ends_with(&format!(" OPR/{expected_opera}.0.0.0")),
            "Chromium {chromium} should map to OPR/{expected_opera}: {}",
            o.user_agent
        );
    }
    let (first, last) = (anchors[0], anchors[anchors.len() - 1]);
    for bad in [first - 1, last + 1] {
        ChromiumBrand::Opera
            .overlay(bad, Platform::Windows, "ua")
            .expect_err("expected Err");
    }
    for p in [Platform::Android, Platform::IOS] {
        ChromiumBrand::Opera
            .overlay(147, p, "ua")
            .expect_err("expected Err");
    }
}

#[test]
fn error_display_uses_platform_display_not_debug() {
    let err = BrandOverlayError::Unverified {
        brand: ChromiumBrand::Opera,
        chromium_major: 147,
        platform: Platform::MacOS,
    };
    let msg = format!("{err}");
    assert!(
        msg.contains("/ macOS /") || msg.contains("/ macOS"),
        "{msg}"
    );
    assert!(!msg.contains("MacOS"), "{msg}");
}

#[test]
fn an_edge_profile_drops_the_chrome_trust_anchors_and_reference() {
    let edge = crate::Browser::Edge152.branded_profile();
    let chrome = crate::Browser::Chrome152.branded_profile();
    assert!(chrome.tls.request_trust_anchors);
    assert!(chrome.tls.fingerprint.is_some());
    assert!(!edge.tls.request_trust_anchors);
    assert!(edge.tls.fingerprint.is_none());
}

#[test]
fn brand_profile_digest_tracks_brand_rules_and_isolates_unrelated_versions() {
    let edge = BrandRow {
        product: Some("Microsoft Edge"),
        ua_token: Some("Edg"),
        follow_chromium: true,
        desktop_only: true,
        versions: &[],
        header_style: None,
        tls: BrandTls {
            request_trust_anchors: Some(false),
        },
    };
    let edge_changed_tls = BrandRow {
        tls: BrandTls {
            request_trust_anchors: Some(true),
        },
        ..edge
    };
    assert_ne!(
        edge.digest_for("edge", 158),
        edge_changed_tls.digest_for("edge", 158)
    );

    let opera_base = BrandRow {
        product: Some("Opera"),
        ua_token: Some("OPR"),
        follow_chromium: false,
        desktop_only: true,
        versions: &[("157", &["140.0.0.0"])],
        header_style: None,
        tls: BrandTls {
            request_trust_anchors: None,
        },
    };
    let opera_with_158 = BrandRow {
        versions: &[("158", &["141.0.0.0"]), ("157", &["140.0.0.0"])],
        ..opera_base
    };
    let opera_changed_157 = BrandRow {
        versions: &[("157", &["140.1.0.0"])],
        ..opera_base
    };
    assert_eq!(
        opera_base.digest_for("opera", 157),
        opera_with_158.digest_for("opera", 157),
        "adding an Opera 141 row for Chrome 158 must not change Opera 140's digest"
    );
    assert_ne!(
        opera_base.digest_for("opera", 157),
        opera_changed_157.digest_for("opera", 157),
        "changing Opera 140's own version entry must change Opera 140's digest"
    );
}
