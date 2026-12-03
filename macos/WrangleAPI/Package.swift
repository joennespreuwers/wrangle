// swift-tools-version:5.9
// Swift types for the Wrangle daemon API (generated from
// api/wrangle-api.schema.json), for the macOS app and other Swift clients.
import PackageDescription

let package = Package(
    name: "WrangleAPI",
    platforms: [.macOS(.v13)],
    products: [
        .library(name: "WrangleAPI", targets: ["WrangleAPI"]),
    ],
    targets: [
        .target(name: "WrangleAPI"),
        .testTarget(
            name: "WrangleAPITests",
            dependencies: ["WrangleAPI"]
        ),
    ]
)
