import Foundation

/// The Intel worker, not the ARM launcher, loads Apple's D3DMetal framework.
///
/// This fork does not build or ship GPTK by default: with it on, guest D3D12 descriptor handles
/// reach D3DMetal as host pointers in an unsandboxed worker. Only a build made with
/// STEAMAC_GPTK=1 (manual/building.md) carries the worker and adapter; without them GPTK
/// cannot be turned on, whatever the settings, the command line or the environment say.
struct GPTK {
    let framework: String
    let worker: String
    let adapter: String

    /// The worker and adapter this launcher was built with: the app's Contents/Resources and
    /// Contents/Frameworks, or work/out/host/{libexec,lib} next to the dev launcher.
    static let builtInWorker: String = helpers + "/virgl_render_server"
    static let builtInAdapter: String = libraries + "/libd3dmetal-native.dylib"

    private static var hostDirectory: String {
        let exe = Bundle.main.executableURL ?? URL(fileURLWithPath: CommandLine.arguments[0])
        return exe.resolvingSymlinksInPath().deletingLastPathComponent().path + "/host"
    }
    private static var helpers: String { AppBundle.resources ?? hostDirectory + "/libexec" }
    private static var libraries: String {
        AppBundle.resources == nil ? hostDirectory + "/lib" : Bundle.main.bundlePath + "/Contents/Frameworks"
    }

    /// `overrides` (RENDER_SERVER_EXEC_PATH, NPT_D3D12_LIBRARY_PATH) are for the dev launcher only:
    /// the app never takes the worker or the adapter from its environment.
    init(framework: String, overrides: [String: String] = [:]) {
        let overrides = AppBundle.releaseDefaults ? [:] : overrides
        self.init(framework: framework, worker: overrides["RENDER_SERVER_EXEC_PATH"] ?? Self.builtInWorker,
                  adapter: overrides["NPT_D3D12_LIBRARY_PATH"] ?? Self.builtInAdapter)
    }

    /// Explicit paths (self-tests).
    init(framework: String, worker: String, adapter: String) {
        self.framework = framework
        self.worker = worker
        self.adapter = adapter
    }

    static func validFramework(_ path: String) -> Bool {
        guard path.hasPrefix("/") else { return false }
        let base = path + "/Versions/A/"
        return ["D3DMetal", "Resources/libmetalirconverter.dylib", "Resources/libdxccontainer.dylib"].allSatisfy {
            let file = AppBundle.ResourceStatus(path: base + $0)
            return file.regular && file.readable
        }
    }

    // A previous Intel worker can survive a standalone Venus-only renderer rebuild.
    private static let hasNeptune: Bool = {
        guard let renderer = dlopen("@rpath/libvirglrenderer.1.dylib", RTLD_LAZY | RTLD_LOCAL) else { return false }
        defer { dlclose(renderer) }
        guard let query = dlsym(renderer, "virgl_renderer_get_cap_set") else { return false }
        typealias GetCapSet = @convention(c) (UInt32, UnsafeMutablePointer<UInt32>, UnsafeMutablePointer<UInt32>) -> Void
        var version: UInt32 = 0, size: UInt32 = 0
        unsafeBitCast(query, to: GetCapSet.self)(7, &version, &size)
        return size != 0
    }()

    private static func hasRenderer(worker: String, adapter: String) -> Bool {
        AppBundle.ResourceStatus(path: worker).usable && FileManager.default.isReadableFile(atPath: adapter) && hasNeptune
    }

    /// Whether this build carries GPTK (worker, adapter and a Neptune-enabled renderer).
    /// A default build does not; Settings shows the section disabled and says why.
    static let isIncluded: Bool = hasRenderer(worker: builtInWorker, adapter: builtInAdapter)

    static var notIncludedReason: String { String(localized: "This build does not include GPTK.") }

    /// Settings, below the disabled toggle of a build without GPTK.
    static var notIncludedDetail: String {
        notIncludedReason + " "
            + String(localized: "It is left out because games in the VM could make D3DMetal use their values as memory addresses on your Mac. A build made with STEAMAC_GPTK=1 includes it.")
    }

    var unavailableReason: String? {
        // The renderer first: a build without GPTK never looks at the framework path.
        guard Self.hasRenderer(worker: worker, adapter: adapter) else { return Self.notIncludedReason }
        guard Self.validFramework(framework) else {
            return String(localized: "Choose a complete D3DMetal.framework from Apple’s Game Porting Toolkit.")
        }
        guard FileManager.default.isExecutableFile(atPath: "/Library/Apple/usr/libexec/oah/libRosettaRuntime")
                || FileManager.default.isExecutableFile(atPath: "/usr/libexec/rosetta/runtime") else {
            return String(localized: "Install Rosetta to use GPTK.")
        }
        return nil
    }

    /// Configure libkrun and its worker together. Inherited environment variables must
    /// never opt a normal VM into an additional guest-to-host graphics channel. A runtime
    /// that is not available (no worker in this build) is treated as off. Returns whether
    /// GPTK is on for this VM.
    @discardableResult
    static func configure(_ requested: GPTK?) -> Bool {
        let runtime = requested.flatMap { $0.unavailableReason == nil ? $0 : nil }
        func set(_ name: String, _ value: String?) {
            if let value { setenv(name, value, 1) } else { unsetenv(name) }
        }
        set("STEAMAC_NEPTUNE", runtime == nil ? nil : "1")
        set("NPT_CAPSET_D3D12", runtime == nil ? nil : "1")
        set("NPT_BACKEND", runtime == nil ? nil : "d3dmetal")
        set("D3DMETAL_FRAMEWORK_PATH", runtime?.framework)
        set("RENDER_SERVER_EXEC_PATH", runtime?.worker)
        set("NPT_D3D12_LIBRARY_PATH", runtime?.adapter)
        set("NPT_D3D11_LIBRARY_PATH", runtime?.adapter)
        set("NPT_DXGI_LIBRARY_PATH", runtime?.adapter)
        return runtime != nil
    }
}
