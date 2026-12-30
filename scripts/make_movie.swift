// Local two-second movie fixture for the packaged viewer. Runs only on the Mac CI host.
import AVFoundation
import CoreVideo
import Foundation

let url = URL(fileURLWithPath: CommandLine.arguments[1])
let codec: AVVideoCodecType = CommandLine.arguments[2] == "hevc" ? .hevc : .h264
let writer = try AVAssetWriter(outputURL: url, fileType: .mp4)
let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
    AVVideoCodecKey: codec, AVVideoWidthKey: 320, AVVideoHeightKey: 180
])
let attrs = [kCVPixelBufferPixelFormatTypeKey as String: Int(kCVPixelFormatType_32BGRA),
             kCVPixelBufferWidthKey as String: 320, kCVPixelBufferHeightKey as String: 180]
let adaptor = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: input, sourcePixelBufferAttributes: attrs)
precondition(writer.canAdd(input))
writer.add(input)
guard writer.startWriting() else { fatalError(String(describing: writer.error)) }
writer.startSession(atSourceTime: .zero)
for frame in 0..<48 {
    let deadline = Date().addingTimeInterval(10)
    while !input.isReadyForMoreMediaData {
        precondition(Date() < deadline && writer.status == .writing)
        Thread.sleep(forTimeInterval: 0.01)
    }
    var pixel: CVPixelBuffer?
    precondition(CVPixelBufferPoolCreatePixelBuffer(nil, adaptor.pixelBufferPool!, &pixel) == 0)
    let buffer = pixel!
    CVPixelBufferLockBaseAddress(buffer, [])
    let base = CVPixelBufferGetBaseAddress(buffer)!
    for y in 0..<180 {
        let row = base.advanced(by: CVPixelBufferGetBytesPerRow(buffer) * y).assumingMemoryBound(to: UInt32.self)
        for x in 0..<320 {
            row[x] = x < (frame * 6 + 20) ? 0xffff9900 : 0xff2050aa
        }
    }
    CVPixelBufferUnlockBaseAddress(buffer, [])
    precondition(adaptor.append(buffer, withPresentationTime: CMTime(value: Int64(frame), timescale: 24)))
}
input.markAsFinished()
let done = DispatchSemaphore(value: 0)
writer.finishWriting { done.signal() }
precondition(done.wait(timeout: .now() + 30) == .success && writer.status == .completed)
