use super::*;
use crate::tags::find_tag_by_id;

#[test]
fn exposure_time_fraction_and_decimal_round_trip() {
    let from_frac = parse_exposure_time("1/125").unwrap();
    let from_dec = parse_exposure_time("0.008").unwrap();
    assert_eq!(from_frac, Rational { num: 1, den: 125 });
    assert_eq!(from_dec, from_frac);
    assert_eq!(from_dec.format_exposure(), "1/125");

    assert_eq!(
        parse_exposure_time("0.004000s").unwrap(),
        Rational { num: 1, den: 250 }
    );
    assert_eq!(
        parse_exposure_time("2.5").unwrap(),
        Rational { num: 5, den: 2 }
    );
    assert_eq!(
        parse_exposure_time("30").unwrap(),
        Rational { num: 30, den: 1 }
    );
    assert_eq!(parse_exposure_time("1/2").unwrap().format_exposure(), "1/2");

    for bad in ["", "0", "0/10", "1/0", "-1/60", "abc", "1/2/3", "999999"] {
        assert!(parse_exposure_time(bad).is_err(), "should reject {bad:?}");
    }
}

#[test]
fn datetime_and_offset_validation() {
    let dt = parse_exif_datetime("2024:02:29 23:59:59").unwrap();
    assert_eq!(dt.format_exif(), "2024:02:29 23:59:59");
    for bad in [
        "2023:02:29 12:00:00", // non-leap year
        "2024-02-29 12:00:00", // wrong separator
        "2024:13:01 12:00:00",
        "2024:04:31 12:00:00",
        "2024:01:01 24:00:00",
        "2024:01:01 12:60:00",
        "2024:01:01 12:00:60",
        "0000:00:00 00:00:00",
    ] {
        assert!(parse_exif_datetime(bad).is_err(), "should reject {bad:?}");
    }

    assert_eq!(parse_tz_offset("+08:00").unwrap().format_exif(), "+08:00");
    assert_eq!(parse_tz_offset("-05:30").unwrap().format_exif(), "-05:30");
    assert_eq!(parse_tz_offset("-00:00").unwrap().format_exif(), "+00:00");
    assert_eq!(parse_tz_offset("+14:00").unwrap().total_minutes, 840);
    for bad in ["+0800", "Z", "+15:00", "+14:30", "+08:60", "08:00"] {
        assert!(parse_tz_offset(bad).is_err(), "should reject {bad:?}");
    }
}

#[test]
fn f_number_focal_length_ev_iso_rating_orientation() {
    assert_eq!(
        parse_f_number("f/1.8").unwrap(),
        Rational { num: 9, den: 5 }
    );
    assert_eq!(parse_f_number("2.8").unwrap(), Rational { num: 14, den: 5 });
    assert!(parse_f_number("0").is_err());
    assert!(parse_f_number("512").is_err());

    assert_eq!(
        parse_focal_length("50mm").unwrap(),
        Rational { num: 50, den: 1 }
    );
    assert_eq!(
        parse_focal_length("24.5 mm").unwrap(),
        Rational { num: 49, den: 2 }
    );
    assert!(parse_focal_length("0").is_err());

    assert_eq!(
        parse_exposure_compensation("-1/3 EV").unwrap(),
        SignedRational { num: -1, den: 3 }
    );
    assert_eq!(
        parse_exposure_compensation("+0.5").unwrap(),
        SignedRational { num: 1, den: 2 }
    );
    assert_eq!(
        parse_exposure_compensation("0").unwrap(),
        SignedRational { num: 0, den: 1 }
    );
    assert_eq!(
        SignedRational {
            num: i32::MIN,
            den: 1u32 << 31
        }
        .reduced(),
        SignedRational { num: -1, den: 1 }
    );
    assert_eq!(
        SignedRational {
            num: i32::MIN,
            den: 1
        }
        .reduced(),
        SignedRational {
            num: i32::MIN,
            den: 1
        }
    );
    assert!(parse_exposure_compensation("+12").is_err());

    assert_eq!(parse_iso("100").unwrap(), 100);
    assert_eq!(parse_iso("ISO 6400").unwrap(), 6400);
    assert!(parse_iso("0").is_err());
    assert!(parse_iso("102400").is_err());
    assert_eq!(parse_iso_extended("102400").unwrap(), 102_400);
    assert!(parse_iso_extended("20000000").is_err());

    for r in 0..=5 {
        assert_eq!(parse_rating(&r.to_string()).unwrap(), r);
    }
    assert!(parse_rating("-1").is_err());
    assert!(parse_rating("6").is_err());

    for o in 1..=8 {
        assert_eq!(parse_orientation(&o.to_string()).unwrap(), o);
    }
    assert!(parse_orientation("0").is_err());
    assert!(parse_orientation("9").is_err());
}

#[test]
fn gps_decimal_dms_bounds_and_carry() {
    let lat = parse_gps_coord("31° 13' 49.5\" N", GpsAxis::Latitude).unwrap();
    assert!((lat.decimal_degrees - 31.2304166667).abs() < 1e-6);

    let lon = parse_gps_coord("122°25'09.84\"W", GpsAxis::Longitude).unwrap();
    assert!((lon.decimal_degrees - (-122.4194)).abs() < 1e-6);

    let dec_s = parse_gps_coord("-33.8688", GpsAxis::Latitude).unwrap();
    assert!((dec_s.decimal_degrees - (-33.8688)).abs() < 1e-6);

    // Rounding near 60 seconds carries cleanly into minutes/degrees.
    let carry = GpsCoord {
        decimal_degrees: 31.0 + 59.0 / 60.0 + 59.999_99 / 3600.0,
    }
    .to_dms();
    assert_eq!(carry.degrees, 32);
    assert_eq!(carry.minutes, 0);
    assert_eq!(carry.seconds.num, 0);

    for bad in [
        ("90.0001", GpsAxis::Latitude),
        ("-91", GpsAxis::Latitude),
        ("180.1", GpsAxis::Longitude),
        ("-31.2 N", GpsAxis::Latitude),
        ("31.2 E", GpsAxis::Latitude),
        ("31 60 0 N", GpsAxis::Latitude),
        ("31 10 60 N", GpsAxis::Latitude),
        ("NaN", GpsAxis::Latitude),
    ] {
        assert!(
            parse_gps_coord(bad.0, bad.1).is_err(),
            "should reject {bad:?}"
        );
    }

    assert_eq!(parse_gps_altitude("12.5 m").unwrap(), 12.5);
    assert!(parse_gps_altitude("-1000").is_err());
}

#[test]
fn container_and_staging_safety_helpers() {
    assert!(is_jpeg_container(&[0xFF, 0xD8, 0xFF, 0xE1]));
    assert!(is_png_container(b"\x89PNG\r\n\x1a\nxxxx"));
    assert!(is_webp_container(b"RIFF\x00\x00\x00\x00WEBP"));
    assert!(is_heif_or_avif_container(b"\x00\x00\x00\x18ftypheic"));
    assert!(is_heif_or_avif_container(b"\x00\x00\x00\x18ftypavif"));
    assert!(!is_heif_or_avif_container(b"RIFF\x00\x00\x00\x00WEBP"));

    assert_eq!(
        temp_file_name_for("IMG_0001.jpg", 0x2a).unwrap(),
        ".IMG_0001.jpg.albumen-tmp-000000000000002a"
    );
    assert!(temp_file_name_for("../evil.jpg", 1).is_err());
    assert!(temp_file_name_for("a\\b.jpg", 1).is_err());

    let (photo, sibling, elsewhere) = if cfg!(windows) {
        (
            r"C:\photos\a.jpg",
            r"C:\photos\.a.jpg.albumen-tmp-1",
            r"D:\temp\.a.jpg.albumen-tmp-1",
        )
    } else {
        (
            "/photos/a.jpg",
            "/photos/.a.jpg.albumen-tmp-1",
            "/tmp/.a.jpg.albumen-tmp-1",
        )
    };
    assert!(validate_same_directory(Path::new(photo), Path::new(sibling)).is_ok());
    assert!(validate_same_directory(Path::new(photo), Path::new(elsewhere)).is_err());
    assert!(validate_same_directory(Path::new("a.jpg"), Path::new(".a.jpg.albumen-tmp-1")).is_ok());
    assert!(validate_same_directory(Path::new("a.jpg"), Path::new("a.jpg")).is_err());

    assert!(verify_pixel_digest([1; 32], [1; 32]).is_ok());
    assert_eq!(
        verify_pixel_digest([1; 32], [2; 32]).unwrap_err().code(),
        MetadataErrorCode::PixelVerificationFailed
    );

    let ro = find_tag_by_id("composite.image_size").unwrap();
    assert_eq!(
        validate_tag_value(ro, "4000x3000").unwrap_err().code(),
        MetadataErrorCode::ReadOnlyTag
    );
    let comment = find_tag_by_id("exif.user_comment").unwrap();
    assert!(validate_tag_value(comment, "Morning light").is_ok());
    assert_eq!(
        validate_tag_value(comment, r#"{"generator":"test"}"#)
            .unwrap_err()
            .code(),
        MetadataErrorCode::UnsafePayload
    );
    assert_eq!(
        validate_tag_value(comment, "\u{feff}{\"generator\":\"test\"}")
            .unwrap_err()
            .code(),
        MetadataErrorCode::UnsafePayload
    );
    assert_eq!(
        validate_tag_value(comment, " \u{feff}[1,2,3]")
            .unwrap_err()
            .code(),
        MetadataErrorCode::UnsafePayload
    );
}
