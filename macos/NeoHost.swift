// Stable main executable for the login app. Unlike a shell exec, this native
// process stays alive as the responsible app for its dashboard child.
import Foundation

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("Neo: \(message)\n".utf8))
    exit(1)
}

let files = FileManager.default
let home = files.homeDirectoryForCurrentUser
let support = home.appendingPathComponent("Library/Application Support/Neo")
let link = support.appendingPathComponent("neo")
let fallback = support.appendingPathComponent("neo-fallback")
guard CommandLine.arguments.count == 1,
      let root = Bundle.main.object(forInfoDictionaryKey: "NeoProjectPath") as? String,
      let volume = Bundle.main.object(forInfoDictionaryKey: "NeoBuildVolume") as? String,
      !volume.isEmpty else { fail("Unexpected arguments or incomplete installation.") }
let project = URL(fileURLWithPath: root, isDirectory: true)
let release = project.appendingPathComponent("target/release/neo")

// Accept only the configured checkout on its original volume, and files
// owned by this user. Never take a program or arguments from the caller.
func trusted(_ file: URL, directory: Bool = false) -> Bool {
    guard file.resolvingSymlinksInPath().path == file.path,
          let info = try? files.attributesOfItem(atPath: file.path),
          let owner = info[.ownerAccountID] as? NSNumber,
          let mode = info[.posixPermissions] as? NSNumber,
          let type = info[.type] as? FileAttributeType,
          owner.uint32Value == getuid(), mode.intValue & 0o022 == 0 else { return false }
    if directory { return type == .typeDirectory }
    return type == .typeRegular && files.isExecutableFile(atPath: file.path)
}

guard trusted(support, directory: true) else { fail("Check the Neo support directory.") }
let linked = (try? files.destinationOfSymbolicLink(atPath: link.path)) == release.path
let mounted = (try? project.resourceValues(forKeys: [.volumeUUIDStringKey]).volumeUUIDString) == volume
let checkout = mounted && trusted(project, directory: true)
let ready = linked && checkout && trusted(project.appendingPathComponent("target"), directory: true)
    && trusted(release.deletingLastPathComponent(), directory: true) && trusted(release)
guard ready || trusted(fallback) else { fail("No usable dashboard build.") }

let child = Process()
child.executableURL = ready ? release : fallback
child.arguments = ["--live"]
child.currentDirectoryURL = support
var environment = ProcessInfo.processInfo.environment
environment.removeValue(forKey: "NEO_WATCH_RELEASE")
if linked && (ready || !files.fileExists(atPath: release.path)) {
    environment["NEO_WATCH_RELEASE"] = link.path
}
if !checkout && environment["NEO_CLAUDE_CWD"] == root {
    // Don't run Claude in a different project if a drive is replaced.
    environment["NEO_CLAUDE_CWD"] = ""
}
child.environment = environment
do {
    // waitUntilExit polls the run loop. Register before launch so even a
    // child that exits immediately signals the waiting thread exactly once.
    let exited = DispatchSemaphore(value: 0)
    child.terminationHandler = { _ in exited.signal() }
    try child.run()
    // launchd may address only the host. Give the dashboard a chance to
    // clear the device before this process exits. Install after spawning so
    // the dashboard never inherits an ignored termination signal.
    signal(SIGTERM, SIG_IGN)
    let termination = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .global())
    termination.setEventHandler {
        if child.isRunning { child.terminate() }
    }
    termination.resume()
    withExtendedLifetime(termination) {
        exited.wait()
    }
    exit(child.terminationStatus)
} catch {
    fail("Could not start the dashboard.")
}
