//! Experimental scheduling for the frame deadline, confined to owned resources.
//! Enable with DOCKCAP_INTERACTIVE_QOS=1 when comparing frame pacing. Scheduling
//! remains a best-effort hint; denial must never fail pixel or USB delivery.

#[cfg(target_os = "macos")]
mod macos {
    use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
    use std::sync::{Once, OnceLock};

    // Current Apple SDK: sys/qos.h __QOS_ENUM(qos_class, unsigned int,...),
    // pthread/qos.h pthread_set_qos_class_self_np(qos_class_t, int) -> int.
    // These public interfaces have been available since macOS10.10.
    const USER_INTERACTIVE: std::ffi::c_uint = 0x21;
    extern "C" {
        fn qos_class_self() -> std::ffi::c_uint;
        fn pthread_set_qos_class_self_np(
            qos_class: std::ffi::c_uint,
            relative_priority: std::ffi::c_int,
        ) -> std::ffi::c_int;
    }

    fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED
            .get_or_init(|| std::env::var_os("DOCKCAP_INTERACTIVE_QOS").is_some_and(|s| s == "1"))
    }

    fn request_interactive() -> Result<(u32, u32), i32> {
        // SAFETY: These APIs access only the calling thread. The class and zero
        // relative priority are documented valid constants; no pointer crosses FFI.
        let before = unsafe { qos_class_self() };
        let status = unsafe { pthread_set_qos_class_self_np(USER_INTERACTIVE, 0) };
        if status == 0 {
            Ok((before, unsafe { qos_class_self() }))
        } else {
            Err(status)
        }
    }

    pub(crate) fn prioritize_encoder_thread() {
        static INHERITED: Once = Once::new();
        static APPLIED: Once = Once::new();
        static DENIED: Once = Once::new();
        if !enabled() {
            INHERITED.call_once(|| {
                // SAFETY: Read-only query of this owned compression worker.
                let class = unsafe { qos_class_self() };
                eprintln!("frame worker scheduling: inherited_qos=0x{class:x}; interactive experiment disabled");
            });
            return;
        }
        match request_interactive() {
            Ok((before, after)) => APPLIED.call_once(|| {
                eprintln!("frame worker scheduling: inherited_qos=0x{before:x} requested_qos=0x{after:x}");
            }),
            Err(code) => DENIED.call_once(|| {
                eprintln!("frame worker QoS request declined ({code}); continuing with inherited scheduling");
            }),
        }
    }

    pub(crate) fn capture_queue(label: &str) -> DispatchRetained<DispatchQueue> {
        if enabled() {
            // Apple dispatch/queue.h documents these constant arguments. Keep
            // the original serial FIFO policy; only its scheduling hint changes.
            let attr = DispatchQueueAttr::with_qos_class(
                DispatchQueueAttr::SERIAL,
                DispatchQoS::UserInteractive,
                0,
            );
            DispatchQueue::new(label, Some(&attr))
        } else {
            DispatchQueue::new(label, DispatchQueueAttr::SERIAL)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn owned_thread_qos_request_reports_os_result_without_affecting_caller() {
            let caller = unsafe { qos_class_self() };
            std::thread::spawn(|| match request_interactive() {
                Ok((before, after)) => {
                    eprintln!("owned QoS probe: inherited=0x{before:x} requested=0x{after:x}");
                    assert_eq!(after, USER_INTERACTIVE);
                }
                Err(code) => eprintln!("owned QoS probe declined: {code}"),
            })
            .join()
            .unwrap();
            assert_eq!(unsafe { qos_class_self() }, caller);
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos::{capture_queue, prioritize_encoder_thread};

#[cfg(not(target_os = "macos"))]
pub(crate) fn prioritize_encoder_thread() {}
