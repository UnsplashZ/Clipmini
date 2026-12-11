#!/usr/bin/swift
import Foundation

// Generates THIRD-PARTY-NOTICES.txt from `cargo metadata` output, the
// license files in each reachable crate's source directory, and the verified
// upstream texts under packaging/licenses when a published crate omits them.
// The package list is never hard-coded: adding or removing a Cargo dependency
// changes the output the next time the app is assembled.

let licensePrefixes = [
    "license", "licence", "copying", "copyright", "notice", "unlicense",
]

struct UpstreamLicenseSet {
    let noticeFile: String
    let fullTexts: [String: String]
}

// The published objc2-family crates omit license files. These texts are
// reproduced from the same upstream workspace at a fixed revision; the
// generator only uses them when a resolved package has no license file.
let upstreamLicenseSets: [String: UpstreamLicenseSet] = [
    "https://github.com/madsmtm/objc2": UpstreamLicenseSet(
        noticeFile: "objc2/LICENSE.md",
        fullTexts: [
            "MIT": "objc2/LICENSE-MIT.txt",
            "Apache-2.0": "objc2/LICENSE-APACHE.txt",
            "Zlib": "objc2/LICENSE-ZLIB.txt",
        ]
    ),
]

let upstreamLicenseRevision = "ee9a7ada2131f5944b8750428e265c15632f2a19"

func noticeError(_ message: String) -> NSError {
    NSError(domain: "make-notices", code: 1, userInfo: [
        NSLocalizedDescriptionKey: message,
    ])
}

func loadRequiredText(_ url: URL, label: String) throws -> String {
    guard FileManager.default.fileExists(atPath: url.path) else {
        throw noticeError("missing \(label) at \(url.path)")
    }
    let data = try Data(contentsOf: url)
    let text = normalized(String(decoding: data, as: UTF8.self))
    guard !text.isEmpty else {
        throw noticeError("empty \(label) at \(url.path)")
    }
    return text
}

func heading(for text: String) -> String {
    let firstLine = text
        .split(separator: "\n", omittingEmptySubsequences: true)
        .map { $0.trimmingCharacters(in: .whitespaces) }
        .first { !$0.isEmpty } ?? ""
    let cleaned = firstLine.trimmingCharacters(
        in: CharacterSet(charactersIn: "#=*- \t")
    )
    guard cleaned.unicodeScalars.contains(where: { CharacterSet.letters.contains($0) }) else {
        return "Third-party license text"
    }
    return String(cleaned.prefix(100))
}

func normalized(_ text: String) -> String {
    var value = text
        .replacingOccurrences(of: "\r\n", with: "\n")
        .replacingOccurrences(of: "\r", with: "\n")
    if value.hasPrefix("\u{FEFF}") {
        value.removeFirst()
    }
    return value.trimmingCharacters(in: .whitespacesAndNewlines)
}

func licenseFiles(in directory: URL, explicitPath: String?) -> [String] {
    var urls: [URL] = []
    var seen = Set<String>()

    func append(_ url: URL) {
        guard (try? url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true else {
            return
        }
        let key = url.standardizedFileURL.path
        guard seen.insert(key).inserted else { return }
        urls.append(url)
    }

    if let explicitPath, !explicitPath.isEmpty {
        let url = explicitPath.hasPrefix("/")
            ? URL(fileURLWithPath: explicitPath)
            : directory.appendingPathComponent(explicitPath)
        append(url)
    }

    let entries = (try? FileManager.default.contentsOfDirectory(
        at: directory,
        includingPropertiesForKeys: [.isRegularFileKey],
        options: [.skipsHiddenFiles]
    )) ?? []
    for url in entries {
        let name = url.lastPathComponent.lowercased()
        guard licensePrefixes.contains(where: { name.hasPrefix($0) }) else { continue }
        append(url)
    }

    return urls
        .sorted { $0.lastPathComponent < $1.lastPathComponent }
        .compactMap { url in
            guard let data = try? Data(contentsOf: url) else { return nil }
            let text = normalized(String(decoding: data, as: UTF8.self))
            guard !text.isEmpty else { return nil }
            return text
        }
}

func packageLabel(name: String, version: String) -> String {
    "\(name) \(version)"
}

do {
    guard CommandLine.arguments.count == 4 else {
        FileHandle.standardError.write(
            Data("usage: make-notices.swift <cargo-metadata.json> <output.txt> <licenses-dir>\n".utf8)
        )
        exit(64)
    }

    let metadataURL = URL(fileURLWithPath: CommandLine.arguments[1])
    let outputURL = URL(fileURLWithPath: CommandLine.arguments[2])
    let licensesDirectory = URL(fileURLWithPath: CommandLine.arguments[3], isDirectory: true)
    let data = try Data(contentsOf: metadataURL)
    guard let root = try JSONSerialization.jsonObject(with: data) as? [String: Any],
          let rawPackages = root["packages"] as? [[String: Any]] else {
        throw noticeError("cargo metadata is not a package object")
    }

    guard let resolve = root["resolve"] as? [String: Any],
          let nodes = resolve["nodes"] as? [[String: Any]] else {
        throw noticeError("cargo metadata has no resolve graph")
    }
    let workspace = Set((root["workspace_members"] as? [String]) ?? [])
    var dependencies: [String: [String]] = [:]
    for node in nodes {
        guard let id = node["id"] as? String else { continue }
        let deps = (node["deps"] as? [[String: Any]] ?? [])
            .compactMap { $0["pkg"] as? String }
        dependencies[id] = deps
    }
    let roots: [String]
    if let rootID = resolve["root"] as? String {
        roots = [rootID]
    } else {
        roots = Array(workspace)
    }
    guard !roots.isEmpty else {
        throw noticeError("cargo metadata has no resolve root or workspace members")
    }
    var reachable = Set<String>()
    var pending = roots
    while let id = pending.popLast() {
        guard reachable.insert(id).inserted else { continue }
        pending.append(contentsOf: dependencies[id] ?? [])
    }

    var packages: [(name: String, version: String, license: String?, repository: String?,
                    files: [String])] = []

    for raw in rawPackages {
        guard let id = raw["id"] as? String, reachable.contains(id), !workspace.contains(id),
              let name = raw["name"] as? String,
              let version = raw["version"] as? String,
              let manifest = raw["manifest_path"] as? String else {
            continue
        }
        let directory = URL(fileURLWithPath: manifest).deletingLastPathComponent()
        packages.append((
            name,
            version,
            raw["license"] as? String,
            raw["repository"] as? String,
            licenseFiles(in: directory, explicitPath: raw["license_file"] as? String)
        ))
    }

    packages.sort {
        let nameOrder = $0.name.lowercased().compare($1.name.lowercased())
        return nameOrder == .orderedSame ? $0.version < $1.version : nameOrder == .orderedAscending
    }

    var provenance: [String: String] = [:]
    var fallbackCount = 0
    for index in packages.indices {
        guard packages[index].files.isEmpty else { continue }
        guard let upstream = upstreamLicenseSets[packages[index].repository ?? ""] else {
            continue
        }
        let repository = packages[index].repository ?? ""
        var texts: [String] = []

        let noticeURL = licensesDirectory.appendingPathComponent(upstream.noticeFile)
        let noticeText = try loadRequiredText(
            noticeURL,
            label: "upstream license file \(upstream.noticeFile)"
        )
        texts.append(noticeText)
        provenance[noticeText] =
            "\(repository)/blob/\(upstreamLicenseRevision)/"
            + URL(fileURLWithPath: upstream.noticeFile).lastPathComponent

        let expression = packages[index].license ?? ""
        var matchedFullText = false
        for (token, file) in upstream.fullTexts.sorted(by: { $0.key < $1.key }) {
            guard expression.contains(token) else { continue }
            let url = licensesDirectory.appendingPathComponent(file)
            let text = try loadRequiredText(
                url,
                label: "upstream license file \(file)"
            )
            texts.append(text)
            provenance[text] =
                "\(repository)/blob/\(upstreamLicenseRevision)/"
                + URL(fileURLWithPath: file).lastPathComponent
            matchedFullText = true
        }
        guard matchedFullText else {
            throw noticeError(
                "unsupported license expression \(expression) for "
                    + "\(packageLabel(name: packages[index].name, version: packages[index].version))"
            )
        }
        packages[index].files = texts
        fallbackCount += 1
    }

    let unresolved = packages.indices.filter { packages[$0].files.isEmpty }
    if !unresolved.isEmpty {
        let details = unresolved.map { index in
            let package = packages[index]
            return "  \(packageLabel(name: package.name, version: package.version)) - "
                + "\(package.license ?? "license not declared") - "
                + "\(package.repository ?? "no repository")"
        }.joined(separator: "\n")
        throw noticeError(
            "no license text found for reachable packages:\n\(details)\n"
                + "Add a verified upstream license file under packaging/licenses and map its repository."
        )
    }
    if fallbackCount > 0 {
        FileHandle.standardError.write(Data(
            "make-notices: reused verified upstream license text for \(fallbackCount) package(s)\n".utf8
        ))
    }

    var groups: [String: Set<Int>] = [:]
    for (index, package) in packages.enumerated() {
        for text in package.files {
            groups[text, default: []].insert(index)
        }
    }
    let sortedGroups = groups
        .map { (text: $0.key, members: $0.value) }
        .sorted {
            let left = $0.members.min() ?? 0
            let right = $1.members.min() ?? 0
            return left == right ? $0.text < $1.text : left < right
        }

    var lines: [String] = [
        "Clipmini third-party notices",
        "============================",
        "",
        "Clipmini is licensed under the MIT License; see the LICENSE file next to",
        "this notice. The following third-party Rust crates are reachable for the",
        "arm64 macOS build, each under its own license. This file is generated from",
        "Cargo metadata and the license files in the resolved crate sources; when a",
        "published crate omits a license file, a verified upstream workspace text is",
        "used and its source is noted. Do not edit it by hand.",
        "",
        "Packages",
        "--------",
    ]

    for package in packages {
        let label = packageLabel(name: package.name, version: package.version)
        lines.append("\(label) - \(package.license ?? "license not declared")")
        if let repository = package.repository, !repository.isEmpty {
            lines.append("  \(repository)")
        }
    }

    lines.append(contentsOf: [
        "",
        "License texts",
        "-------------",
        "Each distinct license text appears once. The packages listed under a text",
        "use that text; texts reused from an upstream workspace cite their source.",
        "",
    ])

    for (offset, group) in sortedGroups.enumerated() {
        lines.append("[\(offset + 1)] \(heading(for: group.text))")
        lines.append("Packages:")
        for index in group.members.sorted() {
            let package = packages[index]
            lines.append(
                "  \(packageLabel(name: package.name, version: package.version)) - "
                    + "\(package.license ?? "license not declared")"
            )
        }
        if let source = provenance[group.text] {
            lines.append("Source: \(source)")
        }
        lines.append("")
        lines.append(group.text)
        lines.append("")
    }

    lines.append("End of third-party notices.")
    try (lines.joined(separator: "\n") + "\n").write(to: outputURL, atomically: true, encoding: .utf8)
} catch {
    let message = (error as NSError).localizedDescription
    FileHandle.standardError.write(Data("make-notices: \(message)\n".utf8))
    exit(1)
}
