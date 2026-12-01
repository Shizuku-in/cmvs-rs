import CmvsAppleC
import QuartzCore
import SwiftUI

#if os(iOS)
    import AVFAudio
#endif

enum FastForwardKey: UInt32 {
    case shift = 23
    case control = 24
}

@MainActor @Observable final class Playback: NSObject, Identifiable {
    let game: Game
    let font: FontFace
    private(set) var dialogFont: FontFace?
    let fonts: [FontFace]
    let engine = Engine()
    let accessibility = GameAccessibility()
    let cpu = CALayer()
    private(set) var canvasFrame = CGRect.zero
    @ObservationIgnored private var viewportFrame = CGRect.zero
    @ObservationIgnored private var scaledCpuCanvas = false
    private var clock: CADisplayLink?
    @ObservationIgnored private var tickInFlight = false
    @ObservationIgnored private var pendingTickTime: CFTimeInterval?
    private var previous: CFTimeInterval?
    private var frames = 0
    @ObservationIgnored private var measuringPerformance = false
    @ObservationIgnored private var sampleStart: (time: CFTimeInterval, frames: Int)?
    private(set) var framesPerSecond: Double?
    private(set) var debugRecording: DebugRecording?
    private(set) var debugReport: DebugReport?
    private var active = true
    private(set) var interrupted = false
    private var interruptionOngoing = false
    private var routePaused = false
    var audioError: String?
    private var focused = true
    private var closed = false
    private(set) var ready = false
    var canCapture: Bool { ready && frames > 0 && error == nil && dialog == nil }
    var captureError: String?
    var screenshotName: String?
    var didClose: (() -> Void)?
    var clearKeys: (() -> Void)?
    var warp: ((CGPoint) -> Void)?
    var title: String
    private(set) var error: String?
    var dialog: [String: Any]?
    var draft = ""
    var controls = false
    private(set) var lockedFastForward = Set<FastForwardKey>()
    @ObservationIgnored private var keyboardFastForward = Set<FastForwardKey>()
    var fullscreen: ((Bool) -> Void)?
    var windowState: (() -> (windowed: Bool, resizable: Bool))?
    var resizeWindow: ((CGSize) -> Void)?
    var cursorVisible: ((Bool) -> Void)?
    var cursor: (([String: Any]?) -> Void)?
    var closeError: ((String) -> Void)?
    var quit: (() -> Void)?
    var encoding: String
    private var logicalSize: [Int]
    private var viewSize = CGSize.zero
    private var scale: CGFloat = 1
    private var smokeFrames = Int(ProcessInfo.processInfo.environment["CMVS_SMOKE_FRAMES"] ?? "") ?? 0
    init(_ game: Game, _ font: FontFace, _ fonts: [FontFace]) {
        self.game = game
        self.font = font
        self.fonts = fonts
        title = game.name
        encoding = game.info.encoding
        logicalSize = game.info.size
    }
    func start(_ layer: CAMetalLayer, size: CGSize, scale: CGFloat, link: CADisplayLink) {
        guard clock == nil, !closed else {
            link.invalidate()
            return
        }
        clock = link
        link.preferredFrameRateRange = CAFrameRateRange(minimum: 30, maximum: 60, preferred: 60)
        layer.addSublayer(cpu)
        layer.masksToBounds = true
        cpu.contentsGravity = .resize
        resize(size, scale)
        #if os(iOS)
            do {
                if game.options.native_audio {
                    let audio = AVAudioSession.sharedInstance()
                    try audio.setCategory(.playback)
                    try audio.setActive(true)
                    NotificationCenter.default.addObserver(
                        self, selector: #selector(audioInterrupted), name: AVAudioSession.interruptionNotification,
                        object: audio)
                    NotificationCenter.default.addObserver(
                        self, selector: #selector(routeChanged), name: AVAudioSession.routeChangeNotification,
                        object: audio)
                    NotificationCenter.default.addObserver(
                        self, selector: #selector(mediaServicesReset), name: AVAudioSession.mediaServicesWereResetNotification,
                        object: nil)
                }
            } catch {
                fail(error)
                return
            }
        #endif
        let width = UInt32(size.width * scale)
        let height = UInt32(size.height * scale)
        let engine = engine
        let game = game
        let font = font
        let fonts = fonts
        engine.queue.async {
            let result = Result { try engine.open(game, font: font, fonts: fonts, layer: layer, width: width, height: height) }
            DispatchQueue.main.async {
                guard !self.closed else { return }
                do {
                    let info = try result.get()
                    self.encoding = info["encoding"] as? String ?? self.encoding
                    self.logicalSize = info["size"] as? [Int] ?? self.logicalSize
                    self.scaledCpuCanvas = info["scaledCpuCanvas"] as? Bool == true
                    self.ready = true
                    self.display(info)
                    self.syncActivity()
                    link.add(to: .main, forMode: .common)
                } catch { self.fail(error) }
            }
        }
    }
    func resize(_ size: CGSize, _ scale: CGFloat) {
        viewSize = size
        self.scale = scale
        let width = UInt32(size.width * scale)
        let height = UInt32(size.height * scale)
        guard ready else { return }
        let state = windowState?() ?? (windowed: false, resizable: false)
        var rect = [Int32](repeating: 0, count: 4)
        invoke { cmvs_apple_resize($0, width, height, state.windowed, state.resizable, &rect) }
        let frame = CGRect(x: CGFloat(rect[0]) / scale, y: CGFloat(rect[1]) / scale,
                           width: CGFloat(rect[2]) / scale, height: CGFloat(rect[3]) / scale)
        viewportFrame = frame
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        cpu.contentsScale = scale
        cpu.frame = scaledCpuCanvas
            ? CGRect(x: 0, y: 0, width: CGFloat(width) / scale, height: CGFloat(height) / scale)
            : frame
        CATransaction.commit()
        if canvasFrame != frame {
            Task { @MainActor [weak self] in
                guard let self, !self.closed, self.canvasFrame != self.viewportFrame else { return }
                self.canvasFrame = self.viewportFrame
            }
        }
    }
    func canvasRect(_ rect: [Int]) -> CGRect {
        // Read the @Observable trigger while using the current input viewport.
        _ = canvasFrame
        let canvas = viewportFrame
        guard rect.count == 4, logicalSize.count == 2, logicalSize[0] > 0, logicalSize[1] > 0 else { return .zero }
        let sx = canvas.width / CGFloat(logicalSize[0])
        let sy = canvas.height / CGFloat(logicalSize[1])
        return CGRect(x: canvas.minX + CGFloat(rect[0]) * sx, y: canvas.minY + CGFloat(rect[1]) * sy,
                      width: CGFloat(rect[2]) * sx, height: CGFloat(rect[3]) * sy)
    }

    func scene(_ value: Bool) {
        active = value
        syncActivity()
    }
    func focus(_ value: Bool) {
        focused = value
        syncActivity()
    }
    func measurePerformance(_ enabled: Bool) {
        measuringPerformance = enabled
        sampleStart = nil
        framesPerSecond = nil
    }
    private func samplePerformance(at time: CFTimeInterval) {
        guard measuringPerformance else { return }
        if let start = sampleStart {
            let elapsed = time - start.time
            guard elapsed >= 1 else { return }
            framesPerSecond = Double(frames - start.frames) / elapsed
        }
        sampleStart = (time, frames)
    }
    private var paused: Bool { !active || !focused || interrupted || dialog != nil || error != nil }
    var canFastForward: Bool { ready && !closed && !paused }

    func startDebugRecording() {
        guard ready, !closed, error == nil, debugRecording == nil else { return }
        #if os(iOS)
            let platform = "iOS"
            let gestures: Bool? = game.options.gestures
        #else
            let platform = "macOS"
            let gestures: Bool? = nil
        #endif
        debugReport = nil
        debugRecording = DebugRecording(environment: .init(
            platform: platform, metal: game.options.metal,
            nativeAudio: game.options.native_audio, multiTouchGestures: gestures))
    }

    func stopDebugRecording() {
        guard let debugRecording else { return }
        debugReport = debugRecording.finish()
        self.debugRecording = nil
    }

    private func syncActivity() {
        let paused = self.paused
        pendingTickTime = nil
        previous = nil
        sampleStart = nil
        framesPerSecond = nil
        if paused {
            lockedFastForward.removeAll()
            keyboardFastForward.removeAll()
            clearKeys?()
        }
        clock?.isPaused = paused
        if ready { invoke { cmvs_apple_pause($0, paused) } }
    }
    #if os(iOS)
        @objc nonisolated private func audioInterrupted(_ note: Notification) {
            guard let kind = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt else { return }
            let flags = note.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt ?? 0
            DispatchQueue.main.async { [weak self] in
                guard let self, !closed else { return }
                interruptionOngoing = kind == AVAudioSession.InterruptionType.began.rawValue
                interrupted = true
                syncActivity()
                if !interruptionOngoing && !routePaused && AVAudioSession.InterruptionOptions(rawValue: flags).contains(.shouldResume) {
                    resumeAudio()
                } else if !interruptionOngoing { controls = true }
            }
        }
        @objc nonisolated private func routeChanged(_ note: Notification) {
            guard let reason = note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt,
                reason == AVAudioSession.RouteChangeReason.oldDeviceUnavailable.rawValue
            else { return }
            DispatchQueue.main.async { [weak self] in
                guard let self, !closed else { return }
                routePaused = true
                interrupted = true
                controls = true
                syncActivity()
            }
        }
        @objc nonisolated private func mediaServicesReset(_ note: Notification) {
            DispatchQueue.main.async { [weak self] in
                guard let self, !closed else { return }
                interruptionOngoing = false
                interrupted = true
                syncActivity()
                if routePaused { controls = true } else { resumeAudio() }
            }
        }
        func resumeAudio() {
            guard interrupted, !interruptionOngoing, !closed else { return }
            do {
                let audio = AVAudioSession.sharedInstance()
                try audio.setCategory(.playback)
                try audio.setActive(true)
                try engine.queue.sync {
                    if let api = engine.api { try api.check(cmvs_apple_restart_audio(api.handle)) }
                }
                routePaused = false
                interrupted = false
                audioError = nil
                syncActivity()
            } catch {
                controls = true
                audioError = error.localizedDescription
            }
        }
    #endif
    @objc func step(_ link: CADisplayLink) {
        tick(at: link.timestamp)
    }
    private func tick(at time: CFTimeInterval) {
        guard ready, !closed, !paused else { return }
        if tickInFlight {
            // Keep the latest refresh so a small overrun needn't cost another full interval.
            pendingTickTime = time
            return
        }
        let start = previous ?? time - 0.016
        previous = start
        let delta = UInt32(min(250, max(0, (time - start) * 1000)))
        let cpuPresentation: Bool? = game.options.metal ? nil : scaledCpuCanvas
        let recording = debugRecording
        let lastDispatch = recording?.latestDispatch
        let traced = recording != nil
        tickInFlight = true
        engine.queue.async { [engine] in
            let began = traced ? ProcessInfo.processInfo.systemUptime : 0
            var trace = CmvsAppleTickInput()
            let result = Result { try engine.tick(delta, cpuPresentation: cpuPresentation, traced: traced, trace: &trace) }
            let elapsed = traced ? Int((ProcessInfo.processInfo.systemUptime - began) * 1_000_000) : 0
            let input = trace.sampled ? DebugRecording.InputSample(
                primaryHeld: trace.primary_held, touchPositionSampled: trace.touch_position_sampled,
                lastDispatch: lastDispatch) : nil
            DispatchQueue.main.async {
                self.tickInFlight = false
                guard !self.closed, self.error == nil else { return }
                if let recording, recording === self.debugRecording {
                    let status = (try? result.get().status) ?? -1
                    recording.append(.tick(frame: self.frames + 1, deltaMs: delta, elapsedUs: elapsed,
                                           status: .init(rawValue: status) ?? .failed, input: input))
                }
                do { try self.complete(result.get(), at: time) } catch { self.fail(error) }
                if let pending = self.pendingTickTime {
                    self.pendingTickTime = nil
                    self.tick(at: pending)
                }
            }
        }
    }

    private func complete(_ result: Engine.Tick, at time: CFTimeInterval) throws {
        if result.status == 2 {
            finish()
            return
        }
        if result.status == 1 {
            if previous != nil { previous = time }
            frames += 1
            if let image = result.image { cpu.contents = image }
        }
        samplePerformance(at: time)
        for e in result.events {
            switch e["kind"] as? String {
            case "audioPaused":
                interrupted = true
                routePaused = true
                controls = true
                syncActivity()
            case "title": title = e["text"] as? String ?? title
            case "display": display(e)
            case "layout": resize(viewSize, scale)
            case "windowSize":
                if let size = e["size"] as? [Int], size.count == 2 {
                    resizeWindow?(CGSize(width: size[0], height: size[1]))
                }
            case "visibility": cursorVisible?(e["visible"] as? Bool ?? true)
            case "warp":
                if let xy = e["point"] as? [Double], xy.count == 2 { warp?(CGPoint(x: xy[0], y: xy[1])) }
            case "cursor": cursor?(e["cursor"] as? [String: Any])
            case "font":
                let name = e["face"] as? String
                if let id = e["fontID"] as? String { dialogFont = fonts.first { $0.id == id } }
                else if e["fontID"] != nil { dialogFont = nil }
                else if e["default"] as? Bool == true { dialogFont = font }
                else if let name { dialogFont = fonts.first { $0.name == name || $0.family == name } }
                else { dialogFont = nil }
                fallthrough
            case "message", "comment":
                controls = false
                draft = e["text"] as? String ?? ""
                dialog = e
                syncActivity()
            default: break
            }
        }
        if result.status == 1 && !paused && !controls {
            accessibility.update(at: time, engine: engine, cpuFrame: scaledCpuCanvas ? nil : result.image)
        }
        if smokeFrames > 0 && frames == smokeFrames {
            if let path = ProcessInfo.processInfo.environment["CMVS_SMOKE_OUTPUT"] {
                try engine.queue.sync { try engine.screenshot(to: URL(fileURLWithPath: path)) }
            }
            NSLog("CMVS_SMOKE_OK frames=%d", frames)
            finish()
        }
    }
    private func display(_ info: [String: Any]) {
        let filter: CALayerContentsFilter = info["linear"] as? Bool == true ? .linear : .nearest
        cpu.magnificationFilter = filter
        cpu.minificationFilter = filter
        resize(viewSize, scale)
        if let value = info["fullscreen"] as? Bool { fullscreen?(value) }
    }
    func invoke(_ f: (OpaquePointer) -> Int32) {
        guard ready, !closed else { return }
        do { try engine.queue.sync { if let api = engine.api { try api.check(f(api.handle)) } } } catch { fail(error) }
    }
    func enqueueInput(_ action: @escaping @Sendable (OpaquePointer) -> Int32) {
        guard ready, !closed, !paused else { return }
        engine.queue.async { [engine] in
            guard let api = engine.api else { return }
            do { try api.check(action(api.handle)) } catch {
                DispatchQueue.main.async { if !self.closed { self.fail(error) } }
            }
        }
    }

    @discardableResult func pointer(_ point: CGPoint, scale: CGFloat) -> Bool {
        guard ready, !closed, !paused else { return false }
        enqueueInput { cmvs_apple_pointer($0, point.x * scale, point.y * scale) }
        return CGRect(origin: .zero, size: viewSize).contains(point) && viewportFrame.contains(point)
    }
    #if os(iOS)
        func touch(_ id: UInt64, phase: DebugRecording.Phase, x: CGFloat, y: CGFloat) {
            guard ready, !closed, !paused else { return }
            debugRecording?.dispatch(id, phase: phase)
            enqueueInput { cmvs_apple_touch($0, id, phase.nativeCode, x, y) }
        }
    #endif
    func key(_ code: UInt32, _ down: Bool) {
        if let modifier = FastForwardKey(rawValue: code) {
            guard canFastForward else { return }
            if down { keyboardFastForward.insert(modifier) } else { keyboardFastForward.remove(modifier) }
            if lockedFastForward.contains(modifier) { return }
        }
        enqueueInput { cmvs_apple_key($0, code, down) }
    }
    func pulse(_ code: UInt32) {
        key(code, true)
        key(code, false)
    }
    func setFastForward(_ modifier: FastForwardKey, locked: Bool) {
        guard canFastForward else { return }
        if locked { lockedFastForward.insert(modifier) } else { lockedFastForward.remove(modifier) }
        if !keyboardFastForward.contains(modifier) {
            enqueueInput { cmvs_apple_key($0, modifier.rawValue, locked) }
        }
    }
    func capture() {
        guard canCapture else { return }
        do {
            let dir = Library.userFiles.appending(path: "Screenshots")
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            let stamp = Date().ISO8601Format(.iso8601(timeZone: .gmt, includingFractionalSeconds: true))
                .replacingOccurrences(of: ":", with: "-")
            let name = "\(game.filename)-\(stamp).png"
            try engine.queue.sync { try engine.screenshot(to: dir.appending(path: name)) }
            screenshotName = name
        } catch { captureError = error.localizedDescription }
    }
    struct CommentStatus {
        let characters: Int
        let limit: Int
        let bytes: Int?
        let byteLimit: Int
        let problem: String?
    }
    var commentStatus: CommentStatus {
        let limit = dialog?["limit"] as? Int ?? 0
        let byteLimit = dialog?["bytes"] as? Int ?? 0
        let characters = draft.unicodeScalars.count
        let control = draft.unicodeScalars.contains { $0.properties.generalCategory == .control }
        let bytes: Int? = control ? nil : engine.queue.sync {
            guard let api = engine.api else { return nil }
            let size = cmvs_apple_comment_bytes(api.handle, draft)
            return size < 0 ? nil : Int(size)
        }
        let problem: String?
        if control { problem = String(localized: "Remove control characters.") }
        else if characters > limit { problem = String(localized: "The comment has too many characters.") }
        else if let bytes {
            problem = bytes > byteLimit ? String(localized: "The encoded comment exceeds the byte limit.") : nil
        } else { problem = String(localized: "Some characters cannot be encoded in \(encoding).") }
        return CommentStatus(characters: characters, limit: limit, bytes: bytes, byteLimit: byteLimit, problem: problem)
    }

    func fastForwardBinding(_ key: FastForwardKey) -> Binding<Bool> {
        Binding(get: { self.lockedFastForward.contains(key) }, set: { self.setFastForward(key, locked: $0) })
    }

    func answer(_ accepted: Bool, face: FontFace? = nil) {
        guard let e = dialog else { return }
        switch e["kind"] as? String {
        case "comment":
            guard !accepted || commentStatus.problem == nil else { return }
            let id = (e["id"] as? NSNumber)?.uint32Value ?? 0
            invoke { accepted ? cmvs_apple_comment($0, id, draft) : cmvs_apple_comment($0, id, nil) }
        case "font":
            invoke { handle in
                if accepted, let face { return cmvs_apple_font(handle, face.id) }
                return cmvs_apple_font(handle, nil)
            }
        default: invoke { cmvs_apple_message($0, accepted) }
        }
        dialog = nil
        syncActivity()
    }
    func fail(_ cause: Error) {
        debugRecording?.append(.playbackFailed)
        stopDebugRecording()
        if smokeFrames > 0 { NSLog("CMVS_SMOKE playback failed: %@", cause.localizedDescription) }
        clock?.isPaused = true
        if ready { engine.queue.sync { if let api = engine.api { _ = cmvs_apple_pause(api.handle, true) } } }
        error = cause.localizedDescription
    }
    func close() {
        guard !closed else { return }
        closed = true
        debugRecording = nil
        debugReport = nil
        accessibility.enable(false)
        clock?.invalidate()
        clock = nil
        NotificationCenter.default.removeObserver(self)
        defer { quit = nil }
        if !ready {
            let engine = engine
            let report = closeError
            let didClose = didClose
            engine.queue.async {
                do { try engine.close(save: false) }
                catch { DispatchQueue.main.async { report?(error.localizedDescription) } }
                DispatchQueue.main.async { didClose?() }
            }
        } else {
            do {
                try engine.queue.sync {
                    if error == nil && frames > 0 {
                        try? engine.screenshot(to: game.thumbnail)
                    }
                    try engine.close(save: error == nil)
                }
            } catch { closeError?(error.localizedDescription) }
            didClose?()
        }
        ready = false
        #if os(iOS)
            if game.options.native_audio {
                try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
            }
        #endif
    }
    func finish() {
        let exit = quit
        close()
        exit?()
    }
}
