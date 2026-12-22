// Optional macOS COVEN_TUI_DICTATE helper. One explicit invocation, one local draft.
import AVFoundation
import Speech

final class Dictation {
    let engine = AVAudioEngine()
    let request = SFSpeechAudioBufferRecognitionRequest()
    var task: SFSpeechRecognitionTask?
    var silence: Timer?
    var stopping = false

    func start() {
        guard let recognizer = SFSpeechRecognizer(), recognizer.supportsOnDeviceRecognition,
              recognizer.isAvailable else { exit(1) }
        request.requiresOnDeviceRecognition = true
        request.shouldReportPartialResults = true
        let input = engine.inputNode
        let format = input.outputFormat(forBus: 0)
        guard format.channelCount > 0, format.sampleRate > 0 else { exit(1) }
        let tap: AVAudioNodeTapBlock = { [request] buffer, _ in request.append(buffer) }
        if #available(macOS 27, *) {
            do { try input.__installTap(onBus: 0, bufferSize: 1024, format: format, error: (), block: tap) } catch { exit(1) }
        } else {
            input.installTap(onBus: 0, bufferSize: 1024, format: format, block: tap)
        }
        task = recognizer.recognitionTask(with: request) { result, error in
            guard let result else { if error != nil { exit(1) }; return }
            if result.isFinal {
                print(result.bestTranscription.formattedString)
                exit(0)
            }
            self.silence?.invalidate()
            self.silence = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: false) { _ in self.finish() }
        }
        do { try engine.start() } catch { exit(1) }
        DispatchQueue.main.asyncAfter(deadline: .now() + 20) { self.finish() }
    }

    func finish() {
        guard !stopping else { return }
        stopping = true
        engine.stop()
        engine.inputNode.removeTap(onBus: 0)
        request.endAudio()
    }
}

let session = Dictation()
SFSpeechRecognizer.requestAuthorization { status in
    guard status == .authorized else { exit(1) }
    AVCaptureDevice.requestAccess(for: .audio) { allowed in
        guard allowed else { exit(1) }
        DispatchQueue.main.async { session.start() }
    }
}
DispatchQueue.main.asyncAfter(deadline: .now() + 28) { exit(1) }
RunLoop.main.run()
