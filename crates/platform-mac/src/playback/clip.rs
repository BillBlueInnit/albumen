//! Read an embedded Motion Photo through a custom URL. The resource loader
//! has its own serial queue, an open file and only the allowed range of bytes.
use super::{AnyThread, DispatchQueue, NSString, NSURL, Path, Range, Retained, invalid, io};
use objc2::{DefinedClass, define_class, msg_send, runtime::ProtocolObject};
use objc2_av_foundation::{
    AVAssetResourceLoader, AVAssetResourceLoaderDelegate, AVAssetResourceLoadingRequest, AVURLAsset,
};
use objc2_foundation::{NSData, NSObject, NSObjectProtocol};
use std::os::unix::fs::FileExt;

pub(super) struct Clip {
    file: std::fs::File,
    range: Range<u64>,
}
impl Clip {
    pub(super) fn open(path: &Path, range: Range<u64>) -> io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = range.end.saturating_sub(range.start);
        if len == 0 || len > 256 << 20 || range.end > file.metadata()?.len() {
            return Err(invalid());
        }
        Ok(Self { file, range })
    }
    fn respond(&self, req: &AVAssetResourceLoadingRequest) -> io::Result<()> {
        let size = (self.range.end - self.range.start) as i64;
        // SAFETY: request objects belong to this callback and are not saved
        // or shared. NSData copies the initialized slice before we reuse it.
        unsafe {
            if let Some(info) = req.contentInformationRequest() {
                info.setContentType(Some(&NSString::from_str("public.mpeg-4")));
                info.setByteRangeAccessSupported(true);
                info.setContentLength(size);
            }
            if let Some(data) = req.dataRequest() {
                let start = data.requestedOffset();
                let mut pos = data.currentOffset().max(start);
                let end = if data.requestsAllDataToEndOfResource() {
                    size
                } else {
                    start
                        .saturating_add(data.requestedLength() as i64)
                        .min(size)
                };
                if start < 0 || pos > end {
                    return Err(invalid());
                }
                let mut buf = vec![0u8; 128 * 1024];
                while pos < end {
                    if req.isCancelled() {
                        return Ok(());
                    }
                    let n = buf.len().min((end - pos) as usize);
                    self.file
                        .read_exact_at(&mut buf[..n], self.range.start + pos as u64)?;
                    data.respondWithData(&NSData::with_bytes(&buf[..n]));
                    pos += n as i64;
                }
            }
            req.finishLoading();
        }
        Ok(())
    }
}

define_class!(
    // SAFETY: NSObject has no subclass requirements. FileExt positional reads
    // share no cursor and the bounds are immutable after initialization.
    #[unsafe(super = NSObject)]
    #[ivars = Clip]
    pub(super) struct Loader;
    // SAFETY: No additional NSObjectProtocol requirements.
    unsafe impl NSObjectProtocol for Loader {}
    // SAFETY: The signature matches the delegate and every accepted
    // request is completed synchronously on the private queue.
    unsafe impl AVAssetResourceLoaderDelegate for Loader {
        #[unsafe(method(resourceLoader:shouldWaitForLoadingOfRequestedResource:))]
        fn load(
            &self,
            _loader: &AVAssetResourceLoader,
            request: &AVAssetResourceLoadingRequest,
        ) -> bool {
            self.ivars().respond(request).is_ok()
        }
    }
);

pub(super) fn asset(clip: Clip) -> io::Result<(Retained<AVURLAsset>, Retained<Loader>)> {
    let url = NSURL::URLWithString(&NSString::from_str("albumen-clip://local/motion.mp4"))
        .ok_or_else(invalid)?;
    let loader = Loader::alloc().set_ivars(clip);
    let queue = DispatchQueue::new("io.github.billblueinnit.albumen.clip", None);
    // SAFETY: NSObject initialization after setting the sole ivar. AVFoundation
    // retains the queue. Movie keeps the zeroing-weak delegate alive.
    unsafe {
        let delegate: Retained<Loader> = msg_send![super(loader), init];
        let asset = AVURLAsset::URLAssetWithURL_options(&url, None);
        asset
            .resourceLoader()
            .setDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));
        Ok((asset, delegate))
    }
}
