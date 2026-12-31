use frost_vulkan_scale::{DeviceKey, Error, NisConfig, NisScaler};
#[test]
fn nis_normal_artifact_never_opens_vulkan() {
    // External integration tests compile the library without cfg(test).
    let c = NisConfig::new((8, 6), (16, 12), 0.5).unwrap();
    assert!(matches!(
        NisScaler::new(c, usize::MAX),
        Err(Error::Unsupported)
    ));
    assert!(matches!(NisScaler::new_on(c, DeviceKey { device_uuid:[1;16], driver_uuid:[2;16] }),Err(Error::Unsupported)));
}
