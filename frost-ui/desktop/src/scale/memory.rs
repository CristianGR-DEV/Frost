//! Logical RGB payload admission for the synchronous cadence owner. Not a
//! measurement of RSS, allocator overhead, X server/compositor or GPU memory.
pub const PREFERRED_QUEUE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_QUEUE_IMAGES: u64 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueBudget {
    pub image_bytes: u64,
    pub queue_images: usize,
    pub staging_images: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Overflow,
    Budget { needed: u64, limit: u64 },
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("Tamaño o número de fotogramas inválido"),
            Self::Overflow => f.write_str("Desbordamiento del presupuesto de fotogramas"),
            Self::Budget { needed, limit } => write!(
                f, "Cola y preparación de fotogramas: {needed} B necesarios, {limit} B disponibles"
            ),
        }
    }
}
impl std::error::Error for Error {}

impl QueueBudget {
    /// measured_limit is the caller's conservative remaining CPU payload
    /// allowance AFTER fixed capture, transport, overlay and scaling storage.
    /// No measurement: retain the existing 64 MiB preferred queue ceiling.
    /// With known sufficient allowance allow only the exact minimum queue
    /// above 64 MiB, never enlarge it speculatively.
    pub fn select(image_bytes: u64, batch_slots: u32, measured_limit: Option<u64>) -> Result<Self, Error> {
        if image_bytes == 0 || !(1..=3).contains(&batch_slots) {
            return Err(Error::Invalid);
        }
        let minimum_images = 2 + u64::from(batch_slots); // originals + full batch
        // Future async owner must enforce its own lease accounting; this is a
        // conservative payload upper bound for the synchronous path:
        // displayed 1, detached pair refs at most 2, incoming Vec+Arc 2,
        // returned batch N and conversion overlap 1 (even if lifetimes differ).
        let staging_images = u64::from(batch_slots) + 6;
        let staging = image_bytes.checked_mul(staging_images).ok_or(Error::Overflow)?;
        let minimum_queue = image_bytes.checked_mul(minimum_images).ok_or(Error::Overflow)?;
        let minimum_total = staging.checked_add(minimum_queue).ok_or(Error::Overflow)?;
        let queue_limit = match measured_limit {
            Some(limit) => {
                if minimum_total > limit {
                    return Err(Error::Budget { needed: minimum_total, limit });
                }
                (limit - staging).min(PREFERRED_QUEUE_BYTES.max(minimum_queue))
            }
            None => {
                if minimum_queue > PREFERRED_QUEUE_BYTES {
                    return Err(Error::Budget {
                        needed: minimum_queue,
                        limit: PREFERRED_QUEUE_BYTES,
                    });
                }
                PREFERRED_QUEUE_BYTES
            }
        };
        let queue_images = (queue_limit / image_bytes).min(MAX_QUEUE_IMAGES);
        if queue_images < minimum_images {
            return Err(Error::Budget { needed: minimum_queue, limit: queue_limit });
        }
        let queue = queue_images.checked_mul(image_bytes).ok_or(Error::Overflow)?;
        let total_bytes = staging.checked_add(queue).ok_or(Error::Overflow)?;
        Ok(Self {
            image_bytes,
            queue_images: queue_images as usize,
            staging_images,
            total_bytes,
        })
    }

    /// Test a prospective insertion without relying on unbounded addition.
    pub fn has_slot(self, originals: usize, generated: usize) -> bool {
        originals.checked_add(generated).is_some_and(|n| n < self.queue_images)
    }
}

/// Preserve actual frame cadence; exact output resolution is unrelated to
/// this temporal RGB payload size. Old hardware may choose lower processing.
pub fn rgb_bytes(w: u64, h: u64) -> Result<u64, Error> {
    if w == 0 || h == 0 { return Err(Error::Invalid); }
    w.checked_mul(h).and_then(|n| n.checked_mul(3)).ok_or(Error::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIB: u64 = 1024 * 1024;
    #[test]
    fn old_queue_never_exceeds_preferred_on_unknown_budget() {
        for (w, h) in [(1, 1), (1280,720), (1920,1080), (2560,1440)] {
            let frame = rgb_bytes(w,h).unwrap();
            for batch in 1..=3 {
                let p = QueueBudget::select(frame,batch,None).unwrap();
                assert!(p.queue_images >= 2 + batch as usize && p.queue_images <= 24);
                assert!(p.queue_images as u64 * frame <= PREFERRED_QUEUE_BYTES);
                assert_eq!(p.total_bytes, (p.queue_images as u64 + p.staging_images)*frame);
            }
        }
        for (w,h) in [(3840,2160),(7680,4320)] {
            assert!(QueueBudget::select(rgb_bytes(w,h).unwrap(),1,None).is_err());
        }
    }

    #[test]
    fn detected_allowance_grows_only_to_minimum_queue_above_preferred() {
        for (w,h) in [(3840,2160),(7680,4320)] {
            let frame = rgb_bytes(w,h).unwrap();
            for batch in 1..=3 {
                let min_total = (8 + 2*u64::from(batch))*frame;
                let p = QueueBudget::select(frame,batch,Some(min_total)).unwrap();
                assert_eq!(p.queue_images,2+batch as usize);
                assert_eq!(p.total_bytes,min_total);
                assert!(QueueBudget::select(frame,batch,Some(min_total-1)).is_err());
                assert_eq!(QueueBudget::select(frame,batch,Some(16*1024*MIB)).unwrap(),p);
            }
        }
    }

    #[test]
    fn measured_small_budget_shrinks_queue_but_retains_required_batch() {
        let image = 3*MIB;
        let p = QueueBudget::select(image,1,Some(30*MIB)).unwrap();
        assert_eq!((p.queue_images,p.staging_images,p.total_bytes),(3,7,30*MIB));
        assert!(p.has_slot(2,0));
        assert!(!p.has_slot(2,1));
        assert!(!p.has_slot(usize::MAX,1));
        assert!(QueueBudget::select(image,1,Some(30*MIB-1)).is_err());
        let ordinary = QueueBudget::select(image,1,Some(200*MIB)).unwrap();
        assert_eq!(ordinary.queue_images,21);
        assert!(ordinary.total_bytes<=200*MIB);
    }

    #[test]
    fn arithmetic_limits_never_wrap() {
        assert_eq!(rgb_bytes(0,1),Err(Error::Invalid));
        assert_eq!(rgb_bytes(u64::MAX,2),Err(Error::Overflow));
        assert_eq!(QueueBudget::select(1,0,None),Err(Error::Invalid));
        assert_eq!(QueueBudget::select(1,4,None),Err(Error::Invalid));
        assert_eq!(QueueBudget::select(u64::MAX,1,Some(u64::MAX)),Err(Error::Overflow));
        assert_eq!(QueueBudget::select(0,1,None),Err(Error::Invalid));
    }

    #[test]
    fn property_samples_never_exceed_requested_budget() {
        let mut state = 7550u64;
        for _ in 0..50_000 {
            state=state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let image = 1 + state % (110*MIB);
            let slots = 1 + (state%3) as u32;
            let limit = state.rotate_left(17) % (2*1024*MIB);
            if let Ok(p)=QueueBudget::select(image,slots,Some(limit)) {
                assert!(p.total_bytes<=limit);
                let queue=p.queue_images as u64*image;
                let min=(2+u64::from(slots))*image;
                assert!(queue<=PREFERRED_QUEUE_BYTES.max(min));
                assert!(queue>=min);
                assert!(p.queue_images<=24);
            }
        }
    }
}
