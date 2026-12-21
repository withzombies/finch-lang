// One representative of every generated pointer operation.
pub struct Handle {
    value: u32,
}

impl Handle {
    pub fn new(value: u32) -> Self {
        Self { value }
    }

    pub fn read(&self) -> u32 {
        self.value
    }

    pub fn set(&mut self, value: u32) {
        self.value = value;
    }

    pub fn finish(self) -> u32 {
        self.value
    }
}

pub fn read_arg(handle: &Handle) -> u32 {
    handle.read()
}

pub fn set_arg(handle: &mut Handle, value: u32) {
    handle.set(value);
}

pub fn finish_arg(handle: Handle) -> u32 {
    handle.finish()
}

pub fn input(text: String, data: Vec<u8>) -> bool {
    text.as_bytes() == data
}

pub fn output(text: &str, data: &[u8]) -> Result<Option<String>, u8> {
    if data.is_empty() {
        Err(7)
    } else if data == text.as_bytes() {
        Ok(Some(text.to_owned()))
    } else {
        Ok(None)
    }
}

pub fn maybe(handle: Option<&Handle>) -> Option<u32> {
    handle.map(Handle::read)
}

pub fn bytes(data: &[u8]) -> Vec<u8> {
    data.to_vec()
}

pub fn scalar(value: u32) -> u32 {
    value
}

pub async fn finish_async(handle: Handle) -> u32 {
    // Odd values let the caller resume or cancel while the future owns the handle.
    if handle.read() & 1 != 0 {
        let mut first = true;
        core::future::poll_fn(|cx| {
            if core::mem::take(&mut first) {
                cx.waker().wake_by_ref();
                core::task::Poll::Pending
            } else {
                core::task::Poll::Ready(())
            }
        })
        .await;
    }
    handle.finish()
}

pub async fn empty_async() {}
