//! Stable cross-instance device+driver pin. No loader, Vulkan or I/O here.
//! The wire format matches frost-vulkan-demo's optical DeviceKey.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceKey {
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinError {
    Invalid,
    Missing,
    Ambiguous,
}
impl std::fmt::Display for PinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "identidad Vulkan incompleta o inválida",
            Self::Missing => "la GPU/controlador seleccionado ya no está disponible",
            Self::Ambiguous => "identidad Vulkan ambigua",
        })
    }
}
impl std::error::Error for PinError {}

impl DeviceKey {
    pub fn validate(self) -> Result<Self, PinError> {
        if self.device_uuid == [0;16] || self.driver_uuid == [0;16] {
            return Err(PinError::Invalid);
        }
        Ok(self)
    }
}
impl std::fmt::Display for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.device_uuid { write!(f, "{byte:02x}")?; }
        f.write_str(":")?;
        for byte in self.driver_uuid { write!(f, "{byte:02x}")?; }
        Ok(())
    }
}
impl std::str::FromStr for DeviceKey {
    type Err = PinError;
    fn from_str(s: &str) -> Result<Self, PinError> {
        fn uuid(s: &str) -> Result<[u8;16],PinError> {
            if s.len()!=32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(PinError::Invalid);
            }
            let mut out=[0;16];
            for (i,b) in out.iter_mut().enumerate() {
                *b=u8::from_str_radix(&s[i*2..i*2+2],16).map_err(|_| PinError::Invalid)?;
            }
            Ok(out)
        }
        let (device,driver)=s.split_once(':').ok_or(PinError::Invalid)?;
        Self { device_uuid:uuid(device)?,driver_uuid:uuid(driver)? }.validate()
    }
}

/// Return an index only into this exact enumeration snapshot, never a saved
/// enumeration index. Reject duplicates before capability filtering: an
/// unsupported entry cannot make an ambiguous pin unambiguous.
pub(crate) fn resolve<T>(
    requested: DeviceKey,
    devices: &[T],
    key: impl Fn(&T) -> Option<DeviceKey>,
) -> Result<usize, PinError> {
    let requested=requested.validate()?;
    let mut matching=devices.iter().enumerate().filter(|(_,device)| key(device)==Some(requested));
    let (index,_)=matching.next().ok_or(PinError::Missing)?;
    if matching.next().is_some() { return Err(PinError::Ambiguous); }
    Ok(index)
}

/// Pure per-kernel dispatch requirements, in Vulkan logical bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComputeLimits {
    pub invocations: u32,
    pub group_size: [u32;3],
    pub group_count: [u32;3],
    pub push_bytes: u32,
    pub shared_bytes: u32,
    pub storage_descriptors: u32,
    pub bound_sets: u32,
}
impl ComputeLimits {
    pub fn admits(
        self,
        local: [u32;3],
        groups: [u32;3],
        push: u32,
        shared: u32,
        storage: u32,
    ) -> bool {
        !local.contains(&0) && !groups.contains(&0) &&
            local.into_iter().try_fold(1u32,u32::checked_mul).is_some_and(|n| n<=self.invocations) &&
            local.into_iter().zip(self.group_size).all(|(n,max)| n<=max) &&
            groups.into_iter().zip(self.group_count).all(|(n,max)| n<=max) &&
            push<=self.push_bytes && shared<=self.shared_bytes &&
            storage<=self.storage_descriptors && self.bound_sets>=1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(device:u8,driver:u8)->DeviceKey { DeviceKey{device_uuid:[device;16],driver_uuid:[driver;16]} }
    #[test]
    fn exact_reorder_and_driver_mismatch() {
        let a=key(1,2); let b=key(3,2);
        assert_eq!(resolve(a,&[Some(b),Some(a)],|x|*x),Ok(1));
        assert_eq!(resolve(a,&[Some(a),Some(b)],|x|*x),Ok(0));
        assert_eq!(resolve(a,&[Some(b),Some(key(1,4))],|x|*x),Err(PinError::Missing));
        assert_eq!(resolve(a,&[None,Some(b)],|x|*x),Err(PinError::Missing));
        assert_eq!(resolve(a,&[] as &[Option<DeviceKey>],|x|*x),Err(PinError::Missing));
    }
    #[test]
    fn duplicates_and_invalid_pins_reject() {
        let a=key(1,2);
        assert_eq!(resolve(a,&[Some(a),None,Some(a)],|x|*x),Err(PinError::Ambiguous));
        assert_eq!(resolve(key(0,2),&[None,Some(a)],|x|*x),Err(PinError::Invalid));
        assert_eq!(resolve(key(1,0),&[Some(a)],|x|*x),Err(PinError::Invalid));
    }
    #[test]
    fn optical_wire_format_roundtrip() {
        let text=format!("{}:{}","12".repeat(16),"AB".repeat(16));
        assert_eq!(text.parse::<DeviceKey>(),Ok(key(0x12,0xab)));
        assert_eq!(key(0x12,0xab).to_string(),text.to_lowercase());
        for bad in ["".into(),"0:1".into(),text.replace(':',"-"),text.replace("AB","00"),text.replace("12","é")] {
            assert_eq!(bad.parse::<DeviceKey>(),Err(PinError::Invalid));
        }
    }
    #[test]
    fn explicit_compute_limits() {
        let base=ComputeLimits{invocations:64,group_size:[8,8,1],group_count:[512,512,1],push_bytes:40,shared_bytes:0,storage_descriptors:3,bound_sets:1};
        assert!(base.admits([8,8,1],[512,512,1],40,0,3));
        assert!(!base.admits([8,8,1],[513,512,1],40,0,3));
        assert!(!base.admits([8,8,1],[1,1,1],41,0,3));
        assert!(!base.admits([8,8,1],[1,1,1],40,1,3));
        assert!(!base.admits([8,8,1],[1,1,1],40,0,4));
        assert!(!base.admits([0,8,1],[1,1,1],40,0,3));
        assert!(!base.admits([u32::MAX,u32::MAX,1],[1,1,1],40,0,3));
        assert!(!base.admits([128,1,1],[1,1,1],112,22*1024,3));
    }
}
