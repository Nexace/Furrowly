// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "FurrowlyKit",
    platforms: [.macOS(.v14)],
    products: [
        .library(name: "FurrowlyKit", targets: ["FurrowlyKit"]),
    ],
    targets: [
        .target(name: "FurrowlyKit"),
        .testTarget(name: "FurrowlyKitTests", dependencies: ["FurrowlyKit"]),
    ]
)
