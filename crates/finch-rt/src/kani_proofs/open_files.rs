//! The limit for open files at the start of a program and in its children.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use crate::sched::open_files::{Raised, raised_soft_limit, system_setting};
use rustix::process::Rlimit;

fn any_limit() -> Option<u64> {
    let value = kani::any::<u64>();
    kani::any::<bool>().then_some(value)
}

/// For every limit: the new value is higher than the old one, below each ceiling,
/// and there is one whenever there is room for it.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_open_files_soft_limit() {
    let limit = Rlimit {
        current: any_limit(),
        maximum: any_limit(),
    };
    let system = any_limit();
    let below = |value: u128| {
        let fits = |ceiling: Option<u64>| ceiling.is_none_or(|c| value < u128::from(c));
        fits(limit.maximum) && fits(system) && value < 1 << 20
    };
    let new = raised_soft_limit(limit, system);
    match (new, limit.current) {
        (Some(new), Some(old)) => {
            assert!(new > old, "the limit must go up");
            assert!(
                below(u128::from(new)),
                "the limit must respect each ceiling"
            );
            assert!(!below(u128::from(new) + 1), "the limit must use the room");
        }
        (new, None) => assert!(new.is_none(), "no limit is higher than none"),
        (None, Some(old)) => {
            assert!(!below(u128::from(old) + 1), "there was room for more");
        }
    }
    #[cfg(kani)]
    {
        kani::cover!(new.is_some() && limit.maximum.is_none(), "no hard limit");
        kani::cover!(new.is_some() && new < Some((1 << 20) - 1), "a low ceiling");
        kani::cover!(new.is_none() && limit.current.is_some(), "nothing to raise");
    }
}

/// A child gets the old soft limit, except when somebody has changed the limit.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_open_files_for_child() {
    let limit = || Rlimit {
        current: any_limit(),
        maximum: any_limit(),
    };
    let raised = Raised {
        before: any_limit(),
        after: limit(),
    };
    let now = limit();
    let child = raised.for_child(now);
    let same = now.current == raised.after.current && now.maximum == raised.after.maximum;
    assert_eq!(child.is_some(), same, "only our own change is undone");
    if let Some(child) = child {
        assert_eq!(child.current, raised.before, "the child gets the old limit");
        assert_eq!(child.maximum, now.maximum, "the hard limit stays");
    }
    #[cfg(kani)]
    {
        kani::cover!(child.is_some(), "restored");
        kani::cover!(child.is_none(), "changed by the program");
    }
}

/// The production call hands over a buffer of the size that it names, and ignores
/// it after an error, a short answer or a negative number.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_open_files_system_setting() {
    // The name carries the answer: the return code, the size and the sign.
    unsafe extern "C" fn answer(
        name: *const libc::c_char,
        output: *mut libc::c_void,
        size: *mut libc::size_t,
        new: *mut libc::c_void,
        new_size: libc::size_t,
    ) -> libc::c_int {
        assert!(new.is_null() && new_size == 0, "reading must set nothing");
        // SAFETY: The proof passes a name of three bytes and its NUL. The production
        // function passes a writable output of the size that it names.
        unsafe {
            assert_eq!(size.read(), 4);
            let value = if name.add(2).read() == 1 { 7 } else { -7 };
            output.cast::<libc::c_int>().write(value);
            size.write(if name.add(1).read() == 1 { 4 } else { 2 });
            if name.read() == 1 { 0 } else { -1 }
        }
    }
    let pick = || if kani::any::<bool>() { 1 } else { 2 };
    let name = [pick(), pick(), pick(), 0];
    let text = std::ffi::CStr::from_bytes_with_nul(&name).unwrap_or_default();
    // SAFETY: `answer` uses its arguments only during the call, within their size.
    let value = unsafe { system_setting(text, answer) };
    assert_eq!(value, (name == [1, 1, 1, 0]).then_some(7));
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_open_files_soft_limit();
    proof_open_files_for_child();
    proof_open_files_system_setting();
}
