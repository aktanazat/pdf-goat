import AppKit
import PDFKit

private struct Passage: Decodable {
    let page: Int
    let rect: [CGFloat]
    let text: String?
    let score: Double?
}

struct SearchMatch: Equatable {
    let index: Int
    let page: Int
    let text: String
    let score: Double?
}

private enum SearchResponse: Decodable {
    case results([Passage])
    case failure(String)

    private enum CodingKeys: String, CodingKey {
        case ok, hits, error
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        if try values.decode(Bool.self, forKey: .ok) {
            self = .results(try values.decode([Passage].self, forKey: .hits))
        } else {
            self = .failure(try values.decode(String.self, forKey: .error))
        }
    }
}

@MainActor
final class DocumentSearch: NSObject, NSSearchFieldDelegate, @MainActor PDFDocumentDelegate {
    private static let barHeight: CGFloat = 36

    let view = NSView()
    /// What the bar says: the result shown and how many there are, or why there are none.
    let status = NSTextField(labelWithString: "")
    /// Called on the main actor whenever search matches or the active selection index changes.
    var onMatchesChanged: (([SearchMatch], Int) -> Void)?
    private(set) var matches: [SearchMatch] = []
    private let pdfView: PDFView
    /// The pdf-goat command line a semantic search runs.
    private let executable: URL
    private let field = NSSearchField()
    private let mode = NSSegmentedControl()
    private let previous = NSButton()
    private let next = NSButton()
    private var height: NSLayoutConstraint?
    private var process: Process?
    /// Instant PDFKit results in Words mode.
    private var wordSelections: [PDFSelection] = []
    private var pendingWordSelections: [PDFSelection] = []
    private var activeWordSearch = false
    /// Semantic results returned by `pdf-goat search --meaning`.
    private var passages: [Passage] = []
    private var active = 0

    private var isMeaningMode: Bool { mode.selectedSegment == 1 }
    private var resultCount: Int { isMeaningMode ? passages.count : wordSelections.count }
    var hasResults: Bool { resultCount > 0 }

    init(
        pdfView: PDFView,
        executable: URL = FileManager.default.homeDirectoryForCurrentUser.appending(path: ".local/bin/pdf-goat")
    ) {
        self.pdfView = pdfView
        self.executable = executable
        super.init()
        configure()
    }

    deinit {
        if let process, process.isRunning {
            process.terminate()
        }
    }

    func show(meaning: Bool) {
        let targetSegment = meaning ? 1 : 0
        if mode.selectedSegment != targetSegment {
            clear()
        }
        mode.selectedSegment = targetSegment
        height?.constant = Self.barHeight
        view.isHidden = false
        view.window?.makeFirstResponder(field)
        field.selectText(nil)
        if !isMeaningMode, !field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, !hasResults {
            run(query: field.stringValue)
        }
    }

    @objc func close() {
        clear()
        height?.constant = 0
        view.isHidden = true
        view.window?.makeFirstResponder(pdfView)
    }

    func move(by offset: Int) {
        let total = resultCount
        guard total > 0 else { return }
        active = (active + offset + total) % total
        reveal()
    }

    func selectMatch(at index: Int) {
        guard index >= 0, index < resultCount else { return }
        active = index
        reveal()
    }

    private func configure() {
        view.translatesAutoresizingMaskIntoConstraints = false
        view.isHidden = true
        height = view.heightAnchor.constraint(equalToConstant: 0)
        height?.isActive = true

        field.placeholderString = "Find"
        field.setAccessibilityLabel("Find in document")
        field.sendsWholeSearchString = true
        field.sendsSearchStringImmediately = false
        field.maximumRecents = 0
        field.delegate = self
        field.target = self
        field.action = #selector(search)
        field.setContentHuggingPriority(.defaultLow, for: .horizontal)
        field.widthAnchor.constraint(greaterThanOrEqualToConstant: 160).isActive = true

        mode.segmentCount = 2
        mode.setLabel("Words", forSegment: 0)
        mode.setLabel("Meaning", forSegment: 1)
        mode.selectedSegment = 0
        mode.target = self
        mode.action = #selector(modeChanged)
        mode.setAccessibilityLabel("Search mode")

        status.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
        status.textColor = .secondaryLabelColor
        status.lineBreakMode = .byTruncatingTail
        status.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        status.setContentHuggingPriority(.defaultHigh, for: .horizontal)

        configureNavigation(previous, symbol: "chevron.up", label: "Previous result", action: #selector(previousResult))
        configureNavigation(next, symbol: "chevron.down", label: "Next result", action: #selector(nextResult))

        let done = NSButton(title: "Done", target: self, action: #selector(close))
        done.bezelStyle = .rounded

        let row = NSStackView(views: [field, mode, status, previous, next, done])
        row.orientation = .horizontal
        row.spacing = 8
        row.alignment = .centerY
        row.translatesAutoresizingMaskIntoConstraints = false

        view.addSubview(row)
        NSLayoutConstraint.activate([
            row.leadingAnchor.constraint(equalTo: view.leadingAnchor, constant: 12),
            row.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -12),
            row.centerYAnchor.constraint(equalTo: view.centerYAnchor),
        ])
    }

    private func configureNavigation(_ button: NSButton, symbol: String, label: String, action: Selector) {
        button.image = NSImage(systemSymbolName: symbol, accessibilityDescription: label)
        button.bezelStyle = .rounded
        button.toolTip = label
        button.setAccessibilityLabel(label)
        button.target = self
        button.action = action
        button.isEnabled = false
    }

    @objc private func previousResult() { move(by: -1) }
    @objc private func nextResult() { move(by: 1) }

    @objc private func modeChanged() {
        clear()
        if !isMeaningMode {
            let query = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            if !query.isEmpty {
                run(query: query)
            }
        }
        view.window?.makeFirstResponder(field)
    }

    private func message(_ text: String, error: Bool = false) {
        status.stringValue = text
        status.toolTip = text.isEmpty ? nil : text
        status.textColor = error ? .systemRed : .secondaryLabelColor
        status.setAccessibilityValue(text)
    }

    private func clear() {
        if let process, process.isRunning {
            process.terminate()
        }
        process = nil
        if activeWordSearch {
            pdfView.document?.cancelFindString()
            activeWordSearch = false
        }
        wordSelections = []
        pendingWordSelections = []
        passages = []
        matches = []
        active = 0
        previous.isEnabled = false
        next.isEnabled = false
        pdfView.highlightedSelections = nil
        pdfView.clearSelection()
        message("")
        onMatchesChanged?([], 0)
    }

    func controlTextDidChange(_ notification: Notification) {
        if isMeaningMode {
            clear()
        } else {
            run(query: field.stringValue)
        }
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        guard commandSelector == #selector(NSResponder.cancelOperation(_:)) else { return false }
        close()
        return true
    }

    @objc private func search() {
        if !isMeaningMode, hasResults {
            move(by: 1)
            return
        }
        run(query: field.stringValue)
    }

    /// Searches the document for `query`: incrementally via PDFKit in Words mode,
    /// or via `pdf-goat search --meaning` in Meaning mode.
    func run(query: String) {
        clear()
        let query = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else {
            return
        }
        if !isMeaningMode {
            runWordSearch(query: query)
            return
        }
        runMeaningSearch(query: query)
    }

    private func runWordSearch(query: String) {
        guard let document = pdfView.document else {
            return
        }
        document.delegate = self
        activeWordSearch = true
        pendingWordSelections = []
        message("Searching…")
        document.beginFindString(query, withOptions: .caseInsensitive)
    }

    func didMatchString(_ instance: PDFSelection) {
        guard activeWordSearch else { return }
        pendingWordSelections.append(instance)
    }

    func documentDidEndDocumentFind(_ notification: Notification) {
        guard activeWordSearch else { return }
        activeWordSearch = false
        wordSelections = pendingWordSelections
        pendingWordSelections = []
        matches = wordSelections.enumerated().map { idx, sel in
            let pageNum = sel.pages.first.flatMap { pdfView.document?.index(for: $0) }.map { $0 + 1 } ?? 1
            let copy = (sel.copy() as? PDFSelection) ?? sel
            copy.extendForLineBoundaries()
            let snippet = (copy.string ?? sel.string ?? "")
                .replacingOccurrences(of: "\n", with: " ")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            return SearchMatch(index: idx, page: pageNum, text: snippet, score: nil)
        }
        previous.isEnabled = hasResults
        next.isEnabled = hasResults
        reveal()
    }

    private func runMeaningSearch(query: String) {
        guard let url = pdfView.document?.documentURL else {
            message("Save this document before searching by meaning.", error: true)
            return
        }
        guard FileManager.default.isExecutableFile(atPath: executable.path) else {
            message("Install pdf-goat to search by meaning.", error: true)
            return
        }

        let child = Process()
        let output = Pipe()
        let errors = Pipe()
        child.executableURL = executable
        child.arguments = ["--agent", "search", "--meaning", "--", url.path, query]
        // A find must not spawn the CLI's parallel extraction pool. Cancelling
        // the single child also cancels all work started by this search.
        var environment = ProcessInfo.processInfo.environment
        environment["PDF_GOAT_WORKERS"] = "1"
        child.environment = environment
        child.standardOutput = output
        child.standardError = errors
        do {
            try child.run()
        } catch {
            message(error.localizedDescription, error: true)
            return
        }
        process = child
        message("Searching…")
        let diagnostics = Task.detached {
            errors.fileHandleForReading.readDataToEndOfFile()
        }
        Task.detached { [weak self] in
            let data = output.fileHandleForReading.readDataToEndOfFile()
            child.waitUntilExit()
            let errorData = await diagnostics.value
            await self?.finish(child, data: data, diagnostics: errorData)
        }
    }

    private func finish(_ child: Process, data: Data, diagnostics: Data) {
        guard process === child else { return }
        process = nil
        do {
            let response = try JSONDecoder().decode(SearchResponse.self, from: data)
            switch response {
            case .failure(let error):
                message(error, error: true)
            case .results(let found):
                guard child.terminationStatus == 0 else {
                    message("Search exited before it finished. Try again.", error: true)
                    return
                }
                guard found.allSatisfy(placeable) else {
                    message(Self.unplaceable, error: true)
                    return
                }
                passages = found
                matches = found.enumerated().map { idx, p in
                    let raw = (p.text ?? "").replacingOccurrences(of: "\n", with: " ").trimmingCharacters(in: .whitespacesAndNewlines)
                    let fallback = raw.isEmpty ? "Page \(p.page)" : raw
                    return SearchMatch(index: idx, page: p.page, text: fallback, score: p.score)
                }
                previous.isEnabled = hasResults
                next.isEnabled = hasResults
                reveal()
            }
        } catch {
            let detail = String(decoding: diagnostics, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            message(detail.isEmpty ? "Search did not return a readable result: \(error.localizedDescription)" : detail, error: true)
        }
    }

    private static let unplaceable = "The document changed or a result could not be located. Reopen it and search again."

    /// Whether `passage` names a page of the document and a rectangle with area, checked for
    /// every result before any is shown, without making a selection.
    private func placeable(_ passage: Passage) -> Bool {
        guard passage.page > 0, let document = pdfView.document, passage.page <= document.pageCount,
              passage.rect.count == 4, passage.rect.allSatisfy(\.isFinite) else {
            return false
        }
        return passage.rect[2] > passage.rect[0] && passage.rect[3] > passage.rect[1]
    }

    private func selection(for passage: Passage) -> PDFSelection? {
        guard placeable(passage),
              let page = pdfView.document?.page(at: passage.page - 1),
              let crop = page.pageRef?.getBoxRect(.cropBox) else {
            return nil
        }
        let rect = passage.rect
        // CLI coordinates are crop-local, top-left, unrotated points.
        // PDFKit selections use raw PDF coordinates, even on rotated pages.
        let bounds = CGRect(x: crop.minX + rect[0], y: crop.maxY - rect[3],
                            width: rect[2] - rect[0], height: rect[3] - rect[1])
        return page.selection(for: bounds)
    }

    private func reveal() {
        let total = resultCount
        guard total > 0 else {
            message(isMeaningMode ? "No passages found." : "No matches.")
            return
        }
        let selection: PDFSelection?
        if isMeaningMode {
            selection = self.selection(for: passages[active])
        } else {
            selection = wordSelections[active].copy() as? PDFSelection ?? wordSelections[active]
        }
        guard let selection else {
            message(Self.unplaceable, error: true)
            return
        }
        selection.color = .systemYellow.withAlphaComponent(0.45)
        pdfView.highlightedSelections = [selection]
        pdfView.go(to: selection)
        let noun = isMeaningMode
            ? (total == 1 ? "passage" : "passages")
            : (total == 1 ? "match" : "matches")
        message("\(active + 1) of \(total) \(noun)")
        onMatchesChanged?(matches, active)
    }
}
