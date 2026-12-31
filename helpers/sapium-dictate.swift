import AVFoundation
import Foundation
import Speech

func emit(_ obj: [String: Any]) {
    if let data = try? JSONSerialization.data(withJSONObject: obj),
       let line = String(data: data, encoding: .utf8) {
        print(line)
        fflush(stdout)
    }
}

let localeId = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "zh-CN"
let locale = Locale(identifier: localeId)

guard let recognizer = SFSpeechRecognizer(locale: locale) else {
    emit(["type": "error", "message": "Speech recognizer unavailable for locale \(localeId)"])
    exit(1)
}

let audioEngine = AVAudioEngine()
let requestLock = NSLock()
var currentRequest: SFSpeechAudioBufferRecognitionRequest?
var recognitionTask: SFSpeechRecognitionTask?
var stopping = false
var sessionGen: UInt64 = 0

func stopAndExit(_ code: Int32 = 0) {
    if stopping { return }
    stopping = true
    if audioEngine.isRunning {
        audioEngine.stop()
        audioEngine.inputNode.removeTap(onBus: 0)
    }
    requestLock.lock()
    currentRequest?.endAudio()
    requestLock.unlock()
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) {
        recognitionTask?.cancel()
        exit(code)
    }
}

// Stop gracefully when parent closes stdin or sends SIGTERM/SIGINT.
signal(SIGTERM, SIG_IGN)
signal(SIGINT, SIG_IGN)
let sigTerm = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
sigTerm.setEventHandler { stopAndExit(0) }
sigTerm.resume()
let sigInt = DispatchSource.makeSignalSource(signal: SIGINT, queue: .main)
sigInt.setEventHandler { stopAndExit(0) }
sigInt.resume()

DispatchQueue.global(qos: .utility).async {
    while let _ = readLine(strippingNewline: false) {}
    DispatchQueue.main.async { stopAndExit(0) }
}

func startRecognitionSession() {
    if stopping { return }
    sessionGen &+= 1
    let gen = sessionGen

    recognitionTask?.cancel()
    recognitionTask = nil

    let request = SFSpeechAudioBufferRecognitionRequest()
    request.shouldReportPartialResults = true
    if #available(macOS 13.0, *) {
        request.addsPunctuation = true
    }
    if recognizer.supportsOnDeviceRecognition {
        request.requiresOnDeviceRecognition = true
    }

    requestLock.lock()
    currentRequest = request
    requestLock.unlock()

    recognitionTask = recognizer.recognitionTask(with: request) { result, error in
        DispatchQueue.main.async {
            if gen != sessionGen { return }

            if let result = result {
                let text = result.bestTranscription.formattedString
                if result.isFinal {
                    if !text.isEmpty {
                        emit(["type": "final", "text": text])
                    }
                    if stopping {
                        exit(0)
                    } else {
                        // Seamlessly start a new recognition session after an utterance ends
                        // so pausing and resuming never interrupts or wipes previous text.
                        startRecognitionSession()
                    }
                    return
                } else if !text.isEmpty {
                    emit(["type": "partial", "text": text])
                }
            }

            if error != nil {
                if stopping {
                    exit(0)
                } else {
                    // Restart silently on transient silence/timeout errors so dictation stays alive.
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
                        if !stopping && gen == sessionGen {
                            startRecognitionSession()
                        }
                    }
                }
            }
        }
    }
}

func startAudioAndRecognition() {
    if !recognizer.isAvailable {
        emit(["type": "error", "message": "Speech recognizer is currently unavailable"])
        exit(1)
    }

    let inputNode = audioEngine.inputNode
    let format = inputNode.outputFormat(forBus: 0)
    guard format.sampleRate > 0 && format.channelCount > 0 else {
        emit(["type": "error", "message": "No microphone input device available"])
        exit(1)
    }

    inputNode.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in
        requestLock.lock()
        let req = currentRequest
        requestLock.unlock()
        req?.append(buffer)
    }

    audioEngine.prepare()
    do {
        try audioEngine.start()
    } catch {
        emit(["type": "error", "message": "Failed to start audio engine: \(error.localizedDescription)"])
        exit(1)
    }

    emit(["type": "ready"])
    startRecognitionSession()
}

SFSpeechRecognizer.requestAuthorization { status in
    DispatchQueue.main.async {
        switch status {
        case .authorized:
            startAudioAndRecognition()
        case .denied:
            emit(["type": "error", "message": "Speech Recognition permission denied (enable in System Settings → Privacy & Security → Speech Recognition)"])
            exit(1)
        case .restricted:
            emit(["type": "error", "message": "Speech Recognition is restricted on this device"])
            exit(1)
        case .notDetermined:
            emit(["type": "error", "message": "Speech Recognition permission not determined"])
            exit(1)
        @unknown default:
            emit(["type": "error", "message": "Unknown Speech Recognition authorization status"])
            exit(1)
        }
    }
}

RunLoop.main.run()
