import Cocoa
import Foundation

// Native macOS Menu Bar application for Kiln with a custom glowing Fire icon.
// Manages `kiln serve` (or attaches to an existing instance on :11435) and provides
// 1-click access to the Kiln Chat UI, live telemetry, model loading/unloading, and API URLs.

final class KilnMenuBarApp: NSObject, NSApplicationDelegate {
    private var statusItem: NSStatusItem!
    private let menu = NSMenu()
    private var pollTimer: Timer?
    private var kilnProcess: Process?
    private let port: Int = Int(ProcessInfo.processInfo.environment["KILN_PORT"] ?? "11435") ?? 11435
    private var baseURL: String { "http://127.0.0.1:\(port)" }

    private var serverOnline = false
    private var isGenerating = false
    private var statusSummary = "Starting Kiln server…"
    private var loadedSummary = "No models loaded"
    private var models: [[String: Any]] = []
    private var agents: [[String: Any]] = []
    private var loadedModels: Set<String> = []
    private var updateVersion: String? = nil
    private var updateURL: String = "https://github.com/surenjanath/kiln/releases"
    private var lastUpdateCheck: Date = .distantPast
    private var currentVersion: String = "0.14.0"
    private var currentCommit: String = ""
    private var llamaVersion: String = ""
    private var recoveryAlerts: [String] = []
    private var modelsTotalCount: Int = 0
    private var modelsServableCount: Int = 0

    func applicationDidFinishLaunching(_ notification: Notification) {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        updateTrayIcon(online: false, hot: false)
        statusItem.menu = menu
        rebuildMenu()

        ensureServerRunning()
        pollStatus()
        pollTimer = Timer.scheduledTimer(withTimeInterval: 3.0, repeats: true) { [weak self] _ in
            self?.pollStatus()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        stopManagedServer()
    }

    // MARK: - Custom Vector Fire Icon

    private func makeFireImage(size: CGFloat, online: Bool, hot: Bool) -> NSImage {
        let img = NSImage(size: NSSize(width: size, height: size))
        img.lockFocus()
        defer { img.unlockFocus() }

        guard let ctx = NSGraphicsContext.current?.cgContext else { return img }
        ctx.setAllowsAntialiasing(true)
        ctx.setShouldAntialias(true)

        let scale = size / 64.0
        ctx.saveGState()
        // Flip Y for SVG-style top-down coordinates
        ctx.translateBy(x: 0, y: size)
        ctx.scaleBy(x: scale, y: -scale)

        // Outer flame path (matching kiln fire.svg)
        let outer = CGMutablePath()
        outer.move(to: CGPoint(x: 33.5, y: 6.0))
        outer.addCurve(to: CGPoint(x: 47.5, y: 27.5), control1: CGPoint(x: 33.5, y: 6.0), control2: CGPoint(x: 45.0, y: 16.0))
        outer.addCurve(to: CGPoint(x: 46.5, y: 39.5), control1: CGPoint(x: 49.0, y: 34.0), control2: CGPoint(x: 46.5, y: 39.5))
        outer.addCurve(to: CGPoint(x: 49.0, y: 29.0), control1: CGPoint(x: 48.5, y: 36.5), control2: CGPoint(x: 49.5, y: 33.0))
        outer.addCurve(to: CGPoint(x: 51.0, y: 47.5), control1: CGPoint(x: 53.0, y: 33.5), control2: CGPoint(x: 54.0, y: 41.5))
        outer.addCurve(to: CGPoint(x: 32.0, y: 58.0), control1: CGPoint(x: 47.5, y: 54.5), control2: CGPoint(x: 40.5, y: 58.0))
        outer.addCurve(to: CGPoint(x: 13.0, y: 40.5), control1: CGPoint(x: 22.0, y: 58.0), control2: CGPoint(x: 14.0, y: 50.5))
        outer.addCurve(to: CGPoint(x: 21.0, y: 19.0), control1: CGPoint(x: 12.0, y: 31.0), control2: CGPoint(x: 18.5, y: 23.5))
        outer.addCurve(to: CGPoint(x: 25.0, y: 27.5), control1: CGPoint(x: 21.0, y: 23.0), control2: CGPoint(x: 23.0, y: 26.0))
        outer.addCurve(to: CGPoint(x: 33.5, y: 6.0), control1: CGPoint(x: 23.5, y: 19.5), control2: CGPoint(x: 27.5, y: 11.0))
        outer.closeSubpath()

        let cs = CGColorSpaceCreateDeviceRGB()
        ctx.saveGState()
        ctx.addPath(outer)
        ctx.clip()

        let outerColors: [CGColor]
        if !online {
            outerColors = [
                CGColor(srgbRed: 0.65, green: 0.65, blue: 0.68, alpha: 0.85),
                CGColor(srgbRed: 0.42, green: 0.42, blue: 0.45, alpha: 0.85)
            ]
        } else if hot {
            outerColors = [
                CGColor(srgbRed: 1.00, green: 0.90, blue: 0.42, alpha: 1.0),
                CGColor(srgbRed: 1.00, green: 0.42, blue: 0.12, alpha: 1.0),
                CGColor(srgbRed: 0.92, green: 0.14, blue: 0.14, alpha: 1.0)
            ]
        } else {
            outerColors = [
                CGColor(srgbRed: 1.00, green: 0.82, blue: 0.40, alpha: 1.0),
                CGColor(srgbRed: 1.00, green: 0.42, blue: 0.17, alpha: 1.0),
                CGColor(srgbRed: 0.84, green: 0.16, blue: 0.16, alpha: 1.0)
            ]
        }
        if let grad = CGGradient(colorsSpace: cs, colors: outerColors as CFArray, locations: nil) {
            ctx.drawLinearGradient(grad, start: CGPoint(x: 32, y: 6), end: CGPoint(x: 32, y: 58), options: [])
        }
        ctx.restoreGState()

        // Inner bright flame core
        let inner = CGMutablePath()
        inner.move(to: CGPoint(x: 32.0, y: 24.0))
        inner.addCurve(to: CGPoint(x: 40.0, y: 38.0), control1: CGPoint(x: 32.0, y: 24.0), control2: CGPoint(x: 39.0, y: 30.5))
        inner.addCurve(to: CGPoint(x: 32.0, y: 52.0), control1: CGPoint(x: 41.0, y: 44.5), control2: CGPoint(x: 37.5, y: 51.5))
        inner.addCurve(to: CGPoint(x: 22.5, y: 40.5), control1: CGPoint(x: 26.0, y: 52.5), control2: CGPoint(x: 22.0, y: 47.0))
        inner.addCurve(to: CGPoint(x: 27.5, y: 30.0), control1: CGPoint(x: 23.0, y: 35.5), control2: CGPoint(x: 26.5, y: 32.5))
        inner.addCurve(to: CGPoint(x: 30.5, y: 35.5), control1: CGPoint(x: 27.5, y: 32.5), control2: CGPoint(x: 29.0, y: 34.5))
        inner.addCurve(to: CGPoint(x: 32.0, y: 24.0), control1: CGPoint(x: 29.5, y: 31.0), control2: CGPoint(x: 30.5, y: 27.0))
        inner.closeSubpath()

        ctx.saveGState()
        ctx.addPath(inner)
        ctx.clip()
        let innerColors: [CGColor] = online ? [
            CGColor(srgbRed: 1.00, green: 0.97, blue: 0.78, alpha: 1.0),
            CGColor(srgbRed: 1.00, green: 0.72, blue: 0.16, alpha: 1.0)
        ] : [
            CGColor(srgbRed: 0.85, green: 0.85, blue: 0.88, alpha: 0.85),
            CGColor(srgbRed: 0.65, green: 0.65, blue: 0.68, alpha: 0.85)
        ]
        if let grad2 = CGGradient(colorsSpace: cs, colors: innerColors as CFArray, locations: nil) {
            ctx.drawLinearGradient(grad2, start: CGPoint(x: 32, y: 24), end: CGPoint(x: 32, y: 52), options: [])
        }
        ctx.restoreGState()

        // Bright white-gold ember core when actively generating
        if online {
            ctx.setFillColor(CGColor(srgbRed: 1.0, green: 0.99, blue: 0.92, alpha: hot ? 1.0 : 0.82))
            ctx.fillEllipse(in: CGRect(x: 27.8, y: 41.5, width: 8.4, height: 10.5))
        }

        ctx.restoreGState()
        img.isTemplate = false
        return img
    }

    private func updateTrayIcon(online: Bool, hot: Bool) {
        DispatchQueue.main.async {
            if let btn = self.statusItem.button {
                btn.image = self.makeFireImage(size: 19, online: online, hot: hot)
                btn.toolTip = online
                    ? "Kiln AI Server (\(self.baseURL)) — \(self.loadedSummary)"
                    : "Kiln AI Server — Starting…"
            }
        }
    }

    // MARK: - Server Process Management

    private func findKilnBinary() -> String? {
        let fm = FileManager.default
        // 1. Bundled inside Kiln.app/Contents/MacOS/kiln
        if let bundleBin = Bundle.main.executableURL?.deletingLastPathComponent().appendingPathComponent("kiln").path,
           fm.isExecutableFile(atPath: bundleBin) {
            return bundleBin
        }
        // 2. Workspace release / debug / PATH / cargo bin
        let candidates = [
            ProcessInfo.processInfo.environment["KILN_BIN"] ?? "",
            NSHomeDirectory() + "/Desktop/AI Projects/kiln/target/release/kiln",
            NSHomeDirectory() + "/.cargo/bin/kiln",
            "/usr/local/bin/kiln",
            "/opt/homebrew/bin/kiln"
        ]
        for c in candidates where !c.isEmpty && fm.isExecutableFile(atPath: c) {
            return c
        }
        return nil
    }

    private func ensureServerRunning() {
        // Check if kiln is already listening on `port`; only spawn if not.
        guard let url = URL(string: "\(baseURL)/health") else { return }
        var req = URLRequest(url: url)
        req.timeoutInterval = 0.6
        URLSession.shared.dataTask(with: req) { [weak self] _, resp, _ in
            if let http = resp as? HTTPURLResponse, http.statusCode == 200 {
                return
            }
            self?.startManagedServer()
        }.resume()
    }

    private func startManagedServer() {
        stopManagedServer()
        guard let bin = findKilnBinary() else {
            DispatchQueue.main.async {
                self.statusSummary = "kiln binary not found (run cargo build --release)"
                self.rebuildMenu()
            }
            return
        }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: bin)
        p.arguments = ["serve", "--port", "\(port)"]
        var env = ProcessInfo.processInfo.environment
        let path = env["PATH"] ?? "/usr/bin:/bin"
        if !path.contains("/opt/homebrew/bin") {
            env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:" + path
        }
        p.environment = env

        let logDir = NSHomeDirectory() + "/.cache/kiln/logs"
        try? FileManager.default.createDirectory(atPath: logDir, withIntermediateDirectories: true)
        let logFile = logDir + "/kiln-server.log"
        FileManager.default.createFile(atPath: logFile, contents: nil)
        if let fh = FileHandle(forWritingAtPath: logFile) {
            fh.seekToEndOfFile()
            p.standardOutput = fh
            p.standardError = fh
        }
        do {
            try p.run()
            kilnProcess = p
        } catch {
            DispatchQueue.main.async {
                self.statusSummary = "Failed to start kiln: \(error.localizedDescription)"
                self.rebuildMenu()
            }
        }
    }

    private func stopManagedServer() {
        if let p = kilnProcess, p.isRunning {
            p.terminate()
            p.waitUntilExit()
        }
        kilnProcess = nil
    }

    // MARK: - Auth Token Helper

    private func kilnAuthToken() -> String? {
        let path = NSHomeDirectory() + "/.config/kiln/token"
        guard let raw = try? String(contentsOfFile: path, encoding: .utf8) else { return nil }
        let tok = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return tok.isEmpty ? nil : tok
    }

    private func authRequest(url: URL, method: String = "GET", timeout: TimeInterval = 5.0) -> URLRequest {
        var req = URLRequest(url: url)
        req.httpMethod = method
        req.timeoutInterval = timeout
        if let tok = kilnAuthToken() {
            req.setValue("Bearer \(tok)", forHTTPHeaderField: "Authorization")
        }
        return req
    }

    // MARK: - Live Polling

    private func pollStatus() {
        guard let stURL = URL(string: "\(baseURL)/kiln/status"),
              let modURL = URL(string: "\(baseURL)/kiln/models") else { return }

        let stReq = authRequest(url: stURL, timeout: 1.5)
        URLSession.shared.dataTask(with: stReq) { [weak self] data, resp, _ in
            guard let self else { return }
            guard let http = resp as? HTTPURLResponse, http.statusCode == 200,
                  let data,
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
                self.serverOnline = false
                self.isGenerating = false
                self.statusSummary = "Kiln Offline (:\(self.port))"
                self.loadedSummary = "Click Start Server to launch"
                self.updateTrayIcon(online: false, hot: false)
                DispatchQueue.main.async { self.rebuildMenu() }
                return
            }

            let ver = obj["version"] as? String ?? "0.2.0"
            let commit = obj["commit"] as? String
            let llamaObj = obj["llama_server"] as? [String: Any]
            self.currentVersion = ver
            self.currentCommit = commit ?? ""
            self.llamaVersion = llamaObj?["version"] as? String ?? ""
            self.modelsTotalCount = obj["models_total"] as? Int ?? 0
            self.modelsServableCount = obj["models_servable"] as? Int ?? 0
            let recovery = obj["recovery"] as? [[String: Any]] ?? []
            var alerts: [String] = []
            for r in recovery {
                let st = r["state"] as? String ?? "healthy"
                let m = r["model"] as? String ?? "?"
                let restarts = r["total_restarts"] as? Int ?? 0
                let retryIn = r["retry_in_secs"] as? Int ?? 0
                if st == "circuit_open" {
                    alerts.append("⚠ \(m): crash circuit open (retry in \(retryIn)s)")
                } else if st == "recovering" {
                    alerts.append("↻ \(m): recovering (attempt #\(restarts), backoff \(retryIn)s)")
                } else if st == "degraded" && restarts > 0 {
                    alerts.append("⚡ \(m): recovered (\(restarts) restart\(restarts == 1 ? "" : "s"))")
                }
            }
            self.recoveryAlerts = alerts
            let loaded = obj["loaded"] as? [[String: Any]] ?? []
            var busy = false
            var names = Set<String>()
            var parts: [String] = []
            for b in loaded {
                let m = b["model"] as? String ?? "?"
                names.insert(m)
                if (b["inflight"] as? Int ?? 0) > 0 { busy = true }
                let rss = Double((b["rss_bytes"] as? Int64) ?? 0) / 1e9
                let tel = b["telemetry"] as? [String: Any] ?? [:]
                let hit = (tel["cache_hit_rate"] as? Double ?? 0) * 100.0
                let tps = tel["avg_decode_tps"] as? Double ?? 0
                parts.append(String(format: "%@ (%.1f GB · %.0f%% cache · %.0f t/s)", m, rss, hit, tps))
            }
            self.serverOnline = true
            self.isGenerating = busy
            self.loadedModels = names
            let verTag = commit.map { "v\(ver) (\($0))" } ?? "v\(ver)"
            self.statusSummary = "Kiln \(verTag) — Running (:\(self.port))"
            self.loadedSummary = parts.isEmpty ? "Idle — ready for instant model load" : parts.joined(separator: ", ")
            self.updateTrayIcon(online: true, hot: busy)
            if Date().timeIntervalSince(self.lastUpdateCheck) > 1800 {
                self.checkForUpdates(force: false)
            }

            // Fetch models & Gems list (authenticated with Bearer token from ~/.config/kiln/token)
            URLSession.shared.dataTask(with: self.authRequest(url: modURL)) { mData, _, _ in
                if let mData,
                   let mObj = try? JSONSerialization.jsonObject(with: mData) as? [String: Any],
                   let arr = mObj["models"] as? [[String: Any]] {
                    self.models = arr.filter { ($0["servable"] as? Bool) == true }
                }
                if let aURL = URL(string: "\(self.baseURL)/kiln/agents") {
                    URLSession.shared.dataTask(with: self.authRequest(url: aURL)) { aData, _, _ in
                        if let aData,
                           let aObj = try? JSONSerialization.jsonObject(with: aData) as? [String: Any],
                           let arr = aObj["agents"] as? [[String: Any]] {
                            self.agents = arr
                        }
                        DispatchQueue.main.async { self.rebuildMenu() }
                    }.resume()
                } else {
                    DispatchQueue.main.async { self.rebuildMenu() }
                }
            }.resume()
        }.resume()
    }

    // MARK: - Menu Construction

    private func rebuildMenu() {
        menu.removeAllItems()

        let header = NSMenuItem(title: statusSummary, action: nil, keyEquivalent: "")
        header.isEnabled = false
        menu.addItem(header)

        let sub = NSMenuItem(title: loadedSummary, action: nil, keyEquivalent: "")
        sub.isEnabled = false
        menu.addItem(sub)

        for alertText in recoveryAlerts {
            let ri = NSMenuItem(title: alertText, action: #selector(openLogsFolder), keyEquivalent: "")
            ri.target = self
            menu.addItem(ri)
        }

        // First-Run Setup Checklist (mirrors `kiln doctor`)
        let tokenExists = kilnAuthToken() != nil
        let llamaOK = !llamaVersion.isEmpty
        let modelsOK = modelsServableCount > 0
        let allReady = tokenExists && llamaOK && modelsOK
        let checkMenu = NSMenu()
        let cLlama = NSMenuItem(
            title: llamaOK ? "✓ llama.cpp found (\(llamaVersion))" : "✗ llama.cpp missing (brew install llama.cpp)",
            action: nil, keyEquivalent: ""
        )
        cLlama.isEnabled = false
        checkMenu.addItem(cLlama)
        let cModels = NSMenuItem(
            title: modelsOK ? "✓ Models found (\(modelsServableCount) servable / \(modelsTotalCount) total)" : "✗ No servable GGUF models yet (open Studio → Dashboard)",
            action: modelsOK ? nil : #selector(openWebUI), keyEquivalent: ""
        )
        cModels.target = self
        cModels.isEnabled = !modelsOK
        checkMenu.addItem(cModels)
        let cToken = NSMenuItem(
            title: tokenExists ? "✓ Auth token created (~/.config/kiln/token)" : "✗ Auth token pending (starts with server)",
            action: nil, keyEquivalent: ""
        )
        cToken.isEnabled = false
        checkMenu.addItem(cToken)
        let checkRoot = NSMenuItem(
            title: allReady ? "Setup Checklist ✓ Ready" : "Setup Checklist (Action Needed)",
            action: nil, keyEquivalent: ""
        )
        checkRoot.submenu = checkMenu
        menu.addItem(checkRoot)

        if let upVer = updateVersion {
            let upItem = NSMenuItem(title: "⬆ Update Available: v\(upVer) — Open Release", action: #selector(openReleasePage), keyEquivalent: "")
            upItem.target = self
            menu.addItem(upItem)
        }

        menu.addItem(NSMenuItem.separator())

        let openChat = NSMenuItem(title: "Open Kiln Studio (Chat, Gems & Dashboard)", action: #selector(openWebUI), keyEquivalent: "o")
        openChat.target = self
        menu.addItem(openChat)

        // Custom Gems submenu (pre-warm or copy API model ID)
        let gemsMenu = NSMenu()
        for a in agents {
            let av = a["avatar"] as? String ?? "🔥"
            let name = a["name"] as? String ?? "Gem"
            let id = a["id"] as? String ?? ""
            let mi = NSMenuItem(title: "\(av) \(name)  (gem:\(id)) — Warm & Open", action: #selector(warmAndOpenGem(_:)), keyEquivalent: "")
            mi.target = self
            mi.representedObject = id
            gemsMenu.addItem(mi)
        }
        let gemsRoot = NSMenuItem(title: "Gems / Agents (\(agents.count))", action: nil, keyEquivalent: "")
        gemsRoot.submenu = gemsMenu
        menu.addItem(gemsRoot)

        // Models submenu
        let modelsMenu = NSMenu()
        if models.isEmpty {
            let none = NSMenuItem(title: "No servable GGUF models found", action: nil, keyEquivalent: "")
            none.isEnabled = false
            modelsMenu.addItem(none)
        } else {
            for m in models {
                guard let name = m["name"] as? String else { continue }
                let sizeGB = Double((m["size"] as? Int64) ?? 0) / 1e9
                let isLoaded = loadedModels.contains(name)
                let title = String(format: "%@ (%.1f GB)%@", name, sizeGB, isLoaded ? "  — Click to Unload" : "  — Click to Load")
                let mi = NSMenuItem(title: title, action: #selector(toggleModel(_:)), keyEquivalent: "")
                mi.target = self
                mi.representedObject = name
                mi.state = isLoaded ? .on : .off
                modelsMenu.addItem(mi)
            }
        }
        let modelsRoot = NSMenuItem(title: "Models (\(models.count))", action: nil, keyEquivalent: "")
        modelsRoot.submenu = modelsMenu
        menu.addItem(modelsRoot)

        menu.addItem(NSMenuItem.separator())

        // API URL quick-copy
        let copyOAI = NSMenuItem(title: "Copy OpenAI URL (\(baseURL)/v1)", action: #selector(copyOpenAIURL), keyEquivalent: "")
        copyOAI.target = self
        menu.addItem(copyOAI)

        let copyOllama = NSMenuItem(title: "Copy Ollama URL (\(baseURL))", action: #selector(copyOllamaURL), keyEquivalent: "")
        copyOllama.target = self
        menu.addItem(copyOllama)

        let copyAnth = NSMenuItem(title: "Copy Anthropic URL (\(baseURL)/v1/messages)", action: #selector(copyAnthropicURL), keyEquivalent: "")
        copyAnth.target = self
        menu.addItem(copyAnth)

        menu.addItem(NSMenuItem.separator())

        let restart = NSMenuItem(title: serverOnline ? "Restart Kiln Server" : "Start Kiln Server", action: #selector(restartServer), keyEquivalent: "r")
        restart.target = self
        menu.addItem(restart)

        let clearCache = NSMenuItem(title: "Clear NVMe Prefix Cache", action: #selector(clearPrefixCache), keyEquivalent: "")
        clearCache.target = self
        menu.addItem(clearCache)

        let openLogs = NSMenuItem(title: "Open Logs Folder", action: #selector(openLogsFolder), keyEquivalent: "")
        openLogs.target = self
        menu.addItem(openLogs)

        let checkUp = NSMenuItem(title: "Check for Updates…", action: #selector(checkUpdatesClicked), keyEquivalent: "")
        checkUp.target = self
        menu.addItem(checkUp)

        let aboutItem = NSMenuItem(title: "About Kiln…", action: #selector(showAboutDialog), keyEquivalent: "")
        aboutItem.target = self
        menu.addItem(aboutItem)

        menu.addItem(NSMenuItem.separator())

        let quit = NSMenuItem(title: "Quit Kiln", action: #selector(quitApp), keyEquivalent: "q")
        quit.target = self
        menu.addItem(quit)
    }

    // MARK: - Actions

    @objc private func openWebUI() {
        if let url = URL(string: baseURL) {
            NSWorkspace.shared.open(url)
        }
    }

    @objc private func warmAndOpenGem(_ sender: NSMenuItem) {
        if let id = sender.representedObject as? String,
           let url = URL(string: "\(baseURL)/kiln/agents/\(id)/warm") {
            let req = authRequest(url: url, method: "POST")
            URLSession.shared.dataTask(with: req) { _, _, _ in }.resume()
        }
        openWebUI()
    }

    @objc private func toggleModel(_ sender: NSMenuItem) {
        guard let name = sender.representedObject as? String else { return }
        let isLoaded = loadedModels.contains(name)
        let endpoint = isLoaded ? "/kiln/stop" : "/kiln/warm"
        guard let url = URL(string: baseURL + endpoint) else { return }
        var req = authRequest(url: url, method: "POST")
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        let body: [String: Any] = isLoaded ? ["model": name] : ["model": name, "prefetch": false, "load": true]
        req.httpBody = try? JSONSerialization.data(withJSONObject: body)
        URLSession.shared.dataTask(with: req) { [weak self] _, _, _ in
            self?.pollStatus()
        }.resume()
    }

    private func copyText(_ s: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(s, forType: .string)
    }

    @objc private func copyOpenAIURL() { copyText("\(baseURL)/v1") }
    @objc private func copyOllamaURL() { copyText(baseURL) }
    @objc private func copyAnthropicURL() { copyText("\(baseURL)/v1/messages") }

    @objc private func restartServer() {
        startManagedServer()
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) { [weak self] in self?.pollStatus() }
    }

    @objc private func clearPrefixCache() {
        guard let url = URL(string: "\(baseURL)/kiln/cache") else { return }
        let req = authRequest(url: url, method: "DELETE")
        URLSession.shared.dataTask(with: req) { [weak self] _, _, _ in self?.pollStatus() }.resume()
    }

    @objc private func openLogsFolder() {
        let dir = NSHomeDirectory() + "/.cache/kiln/logs"
        try? FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        NSWorkspace.shared.open(URL(fileURLWithPath: dir))
    }

    @objc private func openReleasePage() {
        if let url = URL(string: updateURL) {
            NSWorkspace.shared.open(url)
        }
    }

    @objc private func checkUpdatesClicked() {
        checkForUpdates(force: true)
    }

    @objc private func showAboutDialog() {
        NSApp.activate(ignoringOtherApps: true)
        let alert = NSAlert()
        alert.messageText = "Kiln v\(currentVersion)"
        var lines = [
            "Ultra-fast local LLM server & AI Agent Studio",
            "Created by Surenjanath Singh",
            ""
        ]
        if !currentCommit.isEmpty { lines.append("Build commit: \(currentCommit)") }
        if !llamaVersion.isEmpty { lines.append("Engine: llama.cpp \(llamaVersion)") }
        lines.append("Endpoint: \(baseURL)")
        lines.append("GitHub: https://github.com/surenjanath/kiln")
        if let up = updateVersion {
            lines.append("\nUpdate available: v\(up)")
        } else {
            lines.append("\nStatus: Up to date")
        }
        alert.informativeText = lines.joined(separator: "\n")
        alert.icon = makeFireImage(size: 64, online: true, hot: true)
        alert.addButton(withTitle: "OK")
        alert.addButton(withTitle: "Open Kiln Studio")
        alert.addButton(withTitle: "GitHub Releases")
        let res = alert.runModal()
        if res == .alertSecondButtonReturn {
            openWebUI()
        } else if res == .alertThirdButtonReturn {
            openReleasePage()
        }
    }

    private func checkForUpdates(force: Bool) {
        lastUpdateCheck = Date()
        guard let url = URL(string: "\(baseURL)/kiln/update-check" + (force ? "?force=1" : "")) else { return }
        URLSession.shared.dataTask(with: authRequest(url: url)) { [weak self] data, _, _ in
            guard let self, let data,
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return }
            let avail = obj["update_available"] as? Bool ?? false
            let latest = obj["latest"] as? String
            if let u = obj["release_url"] as? String { self.updateURL = u }
            self.updateVersion = avail ? latest : nil
            DispatchQueue.main.async { self.rebuildMenu() }
        }.resume()
    }

    @objc private func quitApp() {
        stopManagedServer()
        NSApp.terminate(nil)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory) // Menu bar only (like Ollama), no Dock clutter
let delegate = KilnMenuBarApp()
app.delegate = delegate
app.run()
