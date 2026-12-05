//! Recovery evidence for supervised records that have lost both processes and the job name.
use windows_sys::{Win32::System::EventLog::*, w};

struct Event(EVT_HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns one nonzero event-log handle.
        unsafe { EvtClose(self.0) };
    }
}

fn owned(handle: EVT_HANDLE) -> Option<Event> {
    (handle != 0).then_some(Event(handle))
}

/// Visit kernel startup and clock changes in reverse *record* order. A clock set
/// back before the recorded launch in this boot precludes timestamp-only proof.
/// Missing history, an unsupported event layout or a failed query stays unknown.
pub(super) fn predates_boot(started: u64) -> bool {
    fn check(started: u64) -> Option<bool> {
        let paths = [
            w!("Event/EventData/Data[@Name='StartTime']"),
            w!("Event/EventData/Data[@Name='NewTime']"),
        ];
        // SAFETY: all input strings are static, handles stay owned, and each
        // output buffer below has the documented size and alignment.
        unsafe {
            let query = owned(EvtQuery(
                0,
                w!("System"),
                w!(
                    "*[System[Provider[@Name='Microsoft-Windows-Kernel-General'] and (EventID=12 or EventID=1)]]"
                ),
                EvtQueryChannelPath | EvtQueryReverseDirection,
            ))?;
            let context = owned(EvtCreateRenderContext(
                2,
                paths.as_ptr(),
                EvtRenderContextValues,
            ))?;
            loop {
                let (mut raw, mut count) = (0, 0);
                if EvtNext(query.0, 1, &mut raw, 1000, 0, &mut count) == 0 || count != 1 {
                    return None;
                }
                let event = owned(raw)?;
                let mut values = [EVT_VARIANT::default(); 2];
                let mut used = 0;
                if EvtRender(
                    context.0,
                    event.0,
                    EvtRenderEventValues,
                    size_of_val(&values) as u32,
                    values.as_mut_ptr().cast(),
                    &mut used,
                    &mut count,
                ) == 0
                    || count != 2
                {
                    return None;
                }
                let [boot, changed] = values;
                if boot.Type == EvtVarTypeFileTime as u32 && changed.Type == EvtVarTypeNull as u32 {
                    return Some(started < boot.Anonymous.FileTimeVal);
                }
                if changed.Type != EvtVarTypeFileTime as u32
                    || boot.Type != EvtVarTypeNull as u32
                    || started >= changed.Anonymous.FileTimeVal
                {
                    return None;
                }
            }
        }
    }
    check(started) == Some(true)
}
