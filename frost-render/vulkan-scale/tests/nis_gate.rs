use frost_vulkan_scale::{Error, NisConfig, NisScaler};
#[test]
fn nis_normal_artifact_never_opens_vulkan() {
    // External integration tests compile the library without cfg(test).
    let c = NisConfig::new((8, 6), (16, 12), 0.5).unwrap();
    assert!(matches!(
        NisScaler::new(c, usize::MAX),
        Err(Error::Unsupported)
    ));
}
