import Foundation
import IOKit.ps

/// What the Mac is doing now, as far as a model job cares
public struct Load: Equatable, Sendable {
    public enum Pressure: Int, Sendable, Comparable {
        case normal = 1, warning = 2, critical = 4

        public static func < (a: Pressure, b: Pressure) -> Bool { a.rawValue < b.rawValue }
    }

    public enum Heat: Int, Sendable, Comparable {
        case nominal, fair, serious, critical

        public static func < (a: Heat, b: Heat) -> Bool { a.rawValue < b.rawValue }
    }

    /// The one-minute load average divided by the core count
    public var loadPerCore: Double
    public var memory: Pressure
    public var heat: Heat
    public var onBattery: Bool
    public var lowPower: Bool

    public init(loadPerCore: Double, memory: Pressure, heat: Heat, onBattery: Bool, lowPower: Bool) {
        self.loadPerCore = loadPerCore
        self.memory = memory
        self.heat = heat
        self.onBattery = onBattery
        self.lowPower = lowPower
    }

    public static func now() -> Load {
        var averages = [Double](repeating: 0, count: 3)
        getloadavg(&averages, 3)
        let cores = max(1, ProcessInfo.processInfo.activeProcessorCount)

        var level: Int32 = 1
        var size = MemoryLayout<Int32>.size
        sysctlbyname("kern.memorystatus_vm_pressure_level", &level, &size, nil, 0)

        let heat: Heat
        switch ProcessInfo.processInfo.thermalState {
        case .nominal: heat = .nominal
        case .fair: heat = .fair
        case .serious: heat = .serious
        default: heat = .critical
        }

        var onBattery = false
        if let info = IOPSCopyPowerSourcesInfo()?.takeRetainedValue(),
           let source = IOPSGetProvidingPowerSourceType(info)?.takeUnretainedValue() as String? {
            onBattery = source == kIOPSBatteryPowerValue
        }

        return Load(
            loadPerCore: averages[0] / Double(cores),
            memory: Pressure(rawValue: Int(level)) ?? .normal,
            heat: heat,
            onBattery: onBattery,
            lowPower: ProcessInfo.processInfo.isLowPowerModeEnabled
        )
    }
}

/// When a model job may run. The defaults leave the Mac to its owner: a job waits unless half the cores are free
public struct Limits: Codable, Equatable, Sendable {
    public var maxLoadPerCore: Double = 0.5
    public var runOnBattery: Bool = false

    public init(maxLoadPerCore: Double = 0.5, runOnBattery: Bool = false) {
        self.maxLoadPerCore = maxLoadPerCore
        self.runOnBattery = runOnBattery
    }
}

public enum Verdict: Equatable, Sendable {
    case run
    case wait(String)
}

/// The rule every queued model job asks before it loads a model. A pause always wins
public func mayRun(load: Load, limits: Limits, paused: Bool) -> Verdict {
    if paused {
        return .wait("paused")
    }
    if load.memory > .normal {
        return .wait("memory is under pressure")
    }
    if load.heat > .fair {
        return .wait("the Mac is hot")
    }
    if load.lowPower {
        return .wait("low power mode is on")
    }
    if load.onBattery && !limits.runOnBattery {
        return .wait("on battery")
    }
    if load.loadPerCore > limits.maxLoadPerCore {
        return .wait(String(format: "CPU load is %.2f per core, over %.2f", load.loadPerCore, limits.maxLoadPerCore))
    }
    return .run
}
