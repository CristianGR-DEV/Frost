use frost_vulkan_scale::{fsr1_plan::Precision, DeviceKey, Error, Fsr1Scaler};

#[test]
fn packed_is_unavailable_in_normal_artifact() {
    // This external integration test compiles the library without cfg(test).
    // Unsupported is returned before enumerating or opening any device.
    assert!(matches!(
        Fsr1Scaler::new_with_precision((16, 16), (32, 32), 1, Precision::PackedF16, usize::MAX),
        Err(Error::Unsupported)
    ));
    assert!(matches!(Fsr1Scaler::new_on_with_precision((16,16),(32,32),1,Precision::PackedF16,DeviceKey {device_uuid:[1;16],driver_uuid:[2;16]}),Err(Error::Unsupported)));
}
