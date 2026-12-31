use frost_vulkan_scale::{Config, DeviceKey, Error, Filter, Fsr1Scaler, Layout, PinError, Scaler};

#[test]
fn normal_artifact_rejects_indexes_without_opening_vulkan() {
    let c=Config::new((8,6),(16,12),Filter::Bilinear,Layout::Fit,0).unwrap();
    assert!(matches!(Scaler::new(c,0),Err(Error::Unsupported)));
    assert!(matches!(Fsr1Scaler::new((8,6),(16,12),1,0),Err(Error::Unsupported)));
}

#[test]
fn invalid_pin_rejected_before_vulkan() {
    let key=DeviceKey { device_uuid:[0;16], driver_uuid:[1;16] };
    let c=Config::new((8,6),(16,12),Filter::Bilinear,Layout::Fit,0).unwrap();
    assert!(matches!(Scaler::new_on(c,key),Err(Error::DevicePin(PinError::Invalid))));
    assert!(matches!(Fsr1Scaler::new_on((8,6),(16,12),1,key),Err(Error::DevicePin(PinError::Invalid))));
}
