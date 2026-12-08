// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "BrainApp",
    platforms: [.macOS(.v14)],
    targets: [
        .target(name: "BrainKit", swiftSettings: [.swiftLanguageMode(.v5)]),
        .target(name: "BrainUI", dependencies: ["BrainKit"], swiftSettings: [.swiftLanguageMode(.v5)]),
        .executableTarget(
            name: "BrainApp",
            dependencies: ["BrainUI"],
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
        .testTarget(
            name: "BrainKitTests",
            dependencies: ["BrainKit", "BrainUI"],
            swiftSettings: [.swiftLanguageMode(.v5)]
        ),
    ]
)
