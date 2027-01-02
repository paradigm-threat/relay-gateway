import AVFoundation
import Foundation

let phrase = String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self)
let utterance = AVSpeechUtterance(string: phrase)
utterance.voice = AVSpeechSynthesisVoice(language: "en-US")
let speaker = AVSpeechSynthesizer()
let lock = NSLock()
var samples = Data()
var rate: UInt32 = 0
var done = false
speaker.write(utterance) { audio in
    guard let buffer = audio as? AVAudioPCMBuffer else { return }
    lock.lock()
    defer { lock.unlock() }
    guard buffer.frameLength > 0 else { done = true; return }
    rate = UInt32(buffer.format.sampleRate)
    let count = Int(buffer.frameLength)
    if let pcm = buffer.int16ChannelData {
        samples.append(UnsafeBufferPointer(start: UnsafeRawPointer(pcm[0]).assumingMemoryBound(to: UInt8.self), count: count * 2))
    } else if let pcm = buffer.floatChannelData {
        for n in 0..<count {
            var sample = Int16(max(-1.0, min(1.0, pcm[0][n])) * 32767).littleEndian
            withUnsafeBytes(of: &sample) { samples.append(contentsOf: $0) }
        }
    }
}
let deadline = Date().addingTimeInterval(12)
while Date() < deadline {
    lock.lock()
    let finished = done
    lock.unlock()
    if finished { break }
    _ = RunLoop.current.run(mode: .default, before: Date().addingTimeInterval(0.05))
}
guard done && !samples.isEmpty else { exit(1) }
func append<T: FixedWidthInteger>(_ number: T, to data: inout Data) {
    var le = number.littleEndian
    withUnsafeBytes(of: &le) { data.append(contentsOf: $0) }
}
var wav = Data("RIFF".utf8)
append(UInt32(36 + samples.count), to: &wav)
wav.append(Data("WAVEfmt ".utf8))
append(UInt32(16), to: &wav)
append(UInt16(1), to: &wav)
append(UInt16(1), to: &wav)
append(rate, to: &wav)
append(rate * 2, to: &wav)
append(UInt16(2), to: &wav)
append(UInt16(16), to: &wav)
wav.append(Data("data".utf8))
append(UInt32(samples.count), to: &wav)
wav.append(samples)
FileHandle.standardOutput.write(wav)
