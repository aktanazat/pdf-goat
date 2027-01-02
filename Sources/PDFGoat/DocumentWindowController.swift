import AppKit
import CryptoKit
import OSLog
import PDFKit
import QuartzCore
import UniformTypeIdentifiers

@MainActor
private final class PageField: NSTextField {
    var onBecomeFirstResponder: (() -> Void)?

    override func becomeFirstResponder() -> Bool {
        guard super.becomeFirstResponder() else {
            return false
        }
        onBecomeFirstResponder?()
        return true
    }
}

@MainActor
private struct OutlineEntry {
    let outline: PDFOutline
    let depth: Int
}

private struct RedactionRegion {
    let pageIndex: Int
    /// Unrotated crop-local top-left PDF points `[x0, y0, x1, y1]` for `pdf-goat redact --region`.
    let cropLocalRect: CGRect
    /// Raw PDF page coordinate rect for overlay drawing.
    let pdfRect: CGRect
}

private struct VerifyResponse: Decodable {
    struct Sig: Decodable {
        let signer: String?
        let field: String?
        let intact: Bool?
        let trusted: Bool?
        let valid: Bool?
        let summary: String?
    }
    let ok: Bool
    let signature_count: Int?
    let signatures: [Sig]?
    let error: String?
}

private struct CompareVisualResponse: Decodable {
    let outputs: [String]?
}

/// Interactive drag-to-mark redaction overlay aligned over `PDFView`.
@MainActor
private final class RedactionOverlayView: NSView {
    weak var pdfView: PDFView?
    var regions: [RedactionRegion] = [] {
        didSet { needsDisplay = true }
    }
    var onAddRegion: ((RedactionRegion) -> Void)?
    private var dragStart: CGPoint?
    private var dragCurrent: CGPoint?

    override func hitTest(_ point: NSPoint) -> NSView? {
        isHidden ? nil : self
    }

    override func mouseDown(with event: NSEvent) {
        let p = convert(event.locationInWindow, from: nil)
        dragStart = p
        dragCurrent = p
        needsDisplay = true
    }

    override func mouseDragged(with event: NSEvent) {
        dragCurrent = convert(event.locationInWindow, from: nil)
        needsDisplay = true
    }

    override func mouseUp(with event: NSEvent) {
        defer {
            dragStart = nil
            dragCurrent = nil
            needsDisplay = true
        }
        guard let start = dragStart, let pdfView else { return }
        let end = convert(event.locationInWindow, from: nil)
        let viewRect = CGRect(
            x: min(start.x, end.x),
            y: min(start.y, end.y),
            width: abs(end.x - start.x),
            height: abs(end.y - start.y)
        )
        guard viewRect.width >= 6, viewRect.height >= 6 else { return }
        let centerInPDFView = pdfView.convert(CGPoint(x: viewRect.midX, y: viewRect.midY), from: self)
        guard let page = pdfView.page(for: centerInPDFView, nearest: true),
              let doc = pdfView.document,
              let crop = page.pageRef?.getBoxRect(.cropBox) else { return }
        let rectInPDFView = pdfView.convert(viewRect, from: self)
        let pdfRect = pdfView.convert(rectInPDFView, to: page).intersection(crop)
        guard pdfRect.width >= 1, pdfRect.height >= 1 else { return }
        // Convert raw PDF bottom-left coordinates into unrotated crop-local top-left coordinates.
        let cropLocal = CGRect(
            x: pdfRect.minX - crop.minX,
            y: crop.maxY - pdfRect.maxY,
            width: pdfRect.width,
            height: pdfRect.height
        )
        onAddRegion?(RedactionRegion(pageIndex: doc.index(for: page), cropLocalRect: cropLocal, pdfRect: pdfRect))
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let pdfView, let doc = pdfView.document else { return }
        for region in regions {
            guard let page = doc.page(at: region.pageIndex) else { continue }
            let inPDFView = pdfView.convert(region.pdfRect, from: page)
            let local = convert(inPDFView, from: pdfView)
            NSColor.systemRed.withAlphaComponent(0.28).setFill()
            NSBezierPath(rect: local).fill()
            NSColor.systemRed.setStroke()
            let stroke = NSBezierPath(rect: local)
            stroke.lineWidth = 1.5
            stroke.stroke()
        }
        if let start = dragStart, let cur = dragCurrent {
            let r = CGRect(
                x: min(start.x, cur.x),
                y: min(start.y, cur.y),
                width: abs(cur.x - start.x),
                height: abs(cur.y - start.y)
            )
            NSColor.systemRed.withAlphaComponent(0.18).setFill()
            NSBezierPath(rect: r).fill()
            NSColor.systemRed.setStroke()
            let stroke = NSBezierPath(rect: r)
            stroke.lineWidth = 1.5
            stroke.stroke()
        }
    }
}

@MainActor
final class DocumentWindowController: NSWindowController, NSToolbarDelegate, @MainActor PDFViewDelegate, NSTextFieldDelegate, NSMenuItemValidation, NSToolbarItemValidation, NSTableViewDataSource, NSTableViewDelegate {
    private static let defaultContentSize = NSSize(width: 1120, height: 780)
    private static let motionDuration: TimeInterval = 0.3
    private static let motionTimingFunction = CAMediaTimingFunction(name: .easeInEaseOut)
    private static let widgetAnnotationType = String(PDFAnnotationSubtype.widget.rawValue.dropFirst())
    private static let zoomStep: CGFloat = 1.189207115
    nonisolated private static let cliExecutable = FileManager.default.homeDirectoryForCurrentUser.appending(path: ".local/bin/pdf-goat")

    private let pdfView = PDFView()
    private lazy var documentSearch = DocumentSearch(pdfView: pdfView)
    private let sidebar = NSVisualEffectView()
    private let sidebarMode = NSSegmentedControl(labels: ["Thumbnails", "Contents"], trackingMode: .selectOne, target: nil, action: nil)
    private let sidebarContent = NSView()
    private let outlineScrollView = NSScrollView()
    private let outlineTableView = NSTableView()
    private let matchesScrollView = NSScrollView()
    private let matchesTableView = NSTableView()
    private var outlineEntries: [OutlineEntry] = []
    private var searchMatches: [SearchMatch] = []
    private var sidebarSegments: [String] = ["Thumbnails"]
    private var sidebarContentTopToMode: NSLayoutConstraint?
    private var sidebarContentTopToEdge: NSLayoutConstraint?
    private let splitViewController = NSSplitViewController()
    private var thumbnailView: PDFThumbnailView?
    private var pageField: NSTextField?
    private var pageSuffixField: NSTextField?
    private var pageFieldRequest: String?
    private var preferredNavigationPageIndex: Int?
    private var zoomTarget: CGFloat?
    private var firstVisibleInterval: OSSignpostIntervalState?
    private weak var observedClipView: NSClipView?

    // Document action bar: opt-in form fill, signature verification, redaction controls, visual compare.
    private let actionBar = NSStackView()
    private let actionBarContainer = NSView()
    private var actionBarHeight: NSLayoutConstraint?
    private let formFillButton = NSButton(title: "", target: nil, action: nil)
    private let saveFormButton = NSButton(title: "Save", target: nil, action: nil)
    private let signatureStatusField = NSTextField(labelWithString: "")
    private let signatureDetailsButton = NSButton(title: "Details", target: nil, action: nil)
    private let redactStatusField = NSTextField(labelWithString: "")
    private let redactClearButton = NSButton(title: "Clear", target: nil, action: nil)
    private let redactApplyButton = NSButton(title: "Apply Redactions…", target: nil, action: nil)
    private let compareLabelField = NSTextField(labelWithString: "")
    private let compareDiffButton = NSButton(title: "Visual Diff", target: nil, action: nil)
    private let compareCloseButton = NSButton(title: "Close Compare", target: nil, action: nil)

    private var formWidgetCount = 0
    private var isFormFillEnabled = false
    private var signatureDetailsText: String?
    private var isRedactMode = false
    private var redactionRegions: [RedactionRegion] = []
    private let redactionOverlay = RedactionOverlayView()

    // Synchronized side-by-side visual compare pane.
    private let primaryContainer = NSView()
    private let compareDivider = NSBox()
    private let compareContainer = NSView()
    private let comparePDFView = PDFView()
    private let diffImageView = NSImageView()
    private var primaryTrailingToCanvas: NSLayoutConstraint?
    private var compareLayoutConstraints: [NSLayoutConstraint] = []
    private var compareURL: URL?
    private var compareDiffPages: [Int: URL] = [:]
    private var showingDiffOverlay = false
    private var syncingCompareScroll = false

    init(document: PDFDocument) {
        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: Self.defaultContentSize),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        let sourceURL = document.documentURL
        window.title = sourceURL?.lastPathComponent ?? "PDF Goat"
        window.representedURL = sourceURL
        window.minSize = NSSize(width: 720, height: 500)
        window.tabbingMode = .preferred
        window.titlebarSeparatorStyle = .automatic

        super.init(window: window)

        configureDocumentView()
        window.initialFirstResponder = pdfView
        configureToolbar()
        observePageChanges()
        window.setContentSize(Self.defaultContentSize)
        window.center()
        attach(document)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        nil
    }

    override func showWindow(_ sender: Any?) {
        let firstShow = window.map { !$0.isVisible && !$0.isMiniaturized } ?? true
        super.showWindow(sender)
        window?.displayIfNeeded()
        pageField?.nextKeyView = pdfView
        if firstShow {
            LaunchTrace.signposter.emitEvent("window.shown")
        }
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
    }

    @objc func findWords(_: NSObject?) {
        documentSearch.show(meaning: false)
    }

    @objc func findMeaning(_: NSObject?) {
        documentSearch.show(meaning: true)
    }

    @objc func nextFindResult(_: NSObject?) {
        documentSearch.move(by: 1)
    }

    @objc func previousFindResult(_: NSObject?) {
        documentSearch.move(by: -1)
    }

    @objc private func documentWindowWillClose(_: Notification) {
        documentSearch.close()
    }

    /// Drops the thumbnail view and its PDFKit-rendered images. The only
    /// memory the app can hand back under pressure; `linkThumbnailSidebar`
    /// rebuilds it.
    func releaseThumbnailSidebar() {
        thumbnailView?.removeFromSuperview()
        thumbnailView = nil
    }

    @objc func toggleSidebar(_ sender: NSObject?) {
        splitViewController.toggleSidebar(sender)
    }

    @objc func previousPage(_: NSObject?) {
        navigate(by: -1)
    }

    @objc func nextPage(_: NSObject?) {
        navigate(by: 1)
    }

    private func navigate(by offset: Int) {
        guard let page = page(offsetBy: offset) else {
            return
        }
        navigate(to: page)
    }

    private func navigate(to page: PDFPage) {
        guard let document = pdfView.document else {
            return
        }
        preferredNavigationPageIndex = document.index(for: page)
        pdfView.go(to: page)
    }

    private func page(at index: Int) -> PDFPage? {
        guard let document = pdfView.document, index >= 0, index < document.pageCount else {
            return nil
        }
        return document.page(at: index)
    }

    /// The page with the most visible height is the current page. Candidates
    /// are measured against the live scroll geometry. Heights within one
    /// backing pixel of the maximum are a visual tie: an explicit navigation
    /// destination wins while it stays inside the tie, otherwise the lowest
    /// document index wins, so one scroll position always resolves to one
    /// page. `visiblePages` is a debounced snapshot that can still name the
    /// pre-navigation page, or omit a page that just became visible after a
    /// scale change, so it only seeds the candidate set: `currentPage`'s
    /// neighbours join it, as many as fit the viewport at this scale. Before
    /// PDFKit lays out a fresh document or scroll position every height is
    /// zero, and `currentPage` is the only answer that exists for that
    /// instant.
    private func logicalPage(in document: PDFDocument) -> PDFPage? {
        var candidates = Set(pdfView.visiblePages.map { document.index(for: $0) })
        if let anchorPage = pdfView.currentPage {
            let anchor = document.index(for: anchorPage)
            let anchorHeight = pdfView.convert(anchorPage.bounds(for: pdfView.displayBox), from: anchorPage).height
            let radius = anchorHeight > 0 ? max(1, Int((pdfView.bounds.height / anchorHeight).rounded(.up)) + 1) : 1
            candidates.formUnion((anchor - radius)...(anchor + radius))
        }

        let candidatePages = candidates.sorted().compactMap { page(at: $0) }
        let maximumHeight = candidatePages.reduce(0) { max($0, visibleHeight(of: $1)) }
        guard maximumHeight > 0 else {
            return pdfView.currentPage
        }

        let tieTolerance = 1 / max(window?.backingScaleFactor ?? 1, 1)
        if let preferredIndex = preferredNavigationPageIndex {
            if candidates.contains(preferredIndex), let preferredPage = page(at: preferredIndex) {
                let preferredHeight = visibleHeight(of: preferredPage)
                if preferredHeight > 0, maximumHeight - preferredHeight <= tieTolerance {
                    return preferredPage
                }
            }
            preferredNavigationPageIndex = nil
        }
        return candidatePages.first { maximumHeight - visibleHeight(of: $0) <= tieTolerance }
    }

    /// How much of `page` the viewport shows right now, in view points.
    private func visibleHeight(of page: PDFPage) -> CGFloat {
        let pageBounds = pdfView.convert(page.bounds(for: pdfView.displayBox), from: page)
        return pdfView.bounds.intersection(pageBounds).height
    }

    private func page(offsetBy offset: Int) -> PDFPage? {
        guard let document = pdfView.document, let logical = logicalPage(in: document) else {
            return nil
        }
        return page(at: document.index(for: logical) + offset)
    }

    private func canNavigate(by offset: Int) -> Bool {
        page(offsetBy: offset) != nil
    }

    // `PDFView` implements `goBack:`, `goForward:`, and `goToPage:`, so target-less menu forwards use distinct names.
    @objc func historyGoBack(_ sender: NSObject?) {
        pdfView.goBack(sender)
    }

    @objc func historyGoForward(_ sender: NSObject?) {
        pdfView.goForward(sender)
    }

    @objc func focusPageField(_ sender: NSObject?) {
        guard let window, let pageField else {
            return
        }
        window.makeFirstResponder(pageField)
        pageField.currentEditor()?.selectAll(sender)
    }

    @objc func zoomInPage(_: NSObject?) {
        zoom(by: Self.zoomStep)
    }

    @objc func zoomOutPage(_: NSObject?) {
        zoom(by: 1 / Self.zoomStep)
    }

    @objc func fitPage(_: NSObject?) {
        setScaleFactor(pdfView.scaleFactorForSizeToFit, restoresAutoScale: true)
    }

    @objc func rotateRight(_: NSObject?) {
        guard let document = pdfView.document,
              let page = logicalPage(in: document) ?? pdfView.currentPage else {
            return
        }
        page.rotation = (page.rotation + 90) % 360
        pdfView.layoutDocumentView()
        refreshPageStatus()
    }

    private func zoom(by multiplier: CGFloat) {
        let current = zoomTarget ?? pdfView.scaleFactor
        let target = min(max(current * multiplier, pdfView.minScaleFactor), pdfView.maxScaleFactor)
        setScaleFactor(target)
    }

    private func setScaleFactor(_ target: CGFloat, restoresAutoScale: Bool = false) {
        pdfView.autoScales = false
        zoomTarget = target
        performSmoothly {
            pdfView.animator().scaleFactor = target
        } completion: { [weak self] in
            guard let self, zoomTarget == target else {
                return
            }
            zoomTarget = nil
            if restoresAutoScale {
                pdfView.autoScales = true
            }
        }
    }

    private func performSmoothly(_ changes: () -> Void, completion: @escaping () -> Void) {
        NSAnimationContext.runAnimationGroup { context in
            context.duration = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
                ? 0
                : Self.motionDuration
            context.timingFunction = Self.motionTimingFunction
            context.completionHandler = completion
            changes()
        }
    }

    @objc private func presentOpenPanel(_ sender: NSObject?) {
        (NSApp.delegate as? ApplicationDelegate)?.presentOpenPanel(sender)
    }

    @objc private func pageChanged(_: Notification) {
        if !isFormFillEnabled {
            makeVisibleAnnotationsReadOnly()
        }
        pageFieldRequest = nil
        refreshPageStatus(updatesEditor: true)
        syncComparePage()
        if showingDiffOverlay { updateDiffOverlayImage() }
        if isRedactMode { redactionOverlay.needsDisplay = true }
    }

    @objc private func visiblePagesChanged(_: Notification) {
        if !isFormFillEnabled {
            makeVisibleAnnotationsReadOnly()
        }
        refreshPageStatus()
        if isRedactMode { redactionOverlay.needsDisplay = true }
        // PDFKit posts the first notification before `visiblePages` is
        // populated, so the first layout finishes one turn later.
        guard let interval = firstVisibleInterval else {
            return
        }
        firstVisibleInterval = nil
        DispatchQueue.main.async { [weak self] in
            LaunchTrace.signposter.endInterval("first.visible", interval)
            self?.finishFirstLayout()
        }
    }

    @objc private func liveScrollStarted(_: Notification) {
        pdfView.interpolationQuality = .low
    }

    @objc private func liveScrollEnded(_: Notification) {
        pdfView.interpolationQuality = .high
    }

    @objc private func scrollBoundsChanged(_: Notification) {
        refreshPageStatus()
        if isRedactMode { redactionOverlay.needsDisplay = true }
        syncCompareScrollPosition()
    }

    func pdfViewWillClick(onLink _: PDFView, with url: URL) {
        guard let window, window.attachedSheet == nil else {
            return
        }

        let alert = NSAlert()
        alert.messageText = "External Link Blocked"
        alert.informativeText = "\(url.absoluteString)\n\nPDF Goat blocks documents from opening external apps or websites."
        alert.alertStyle = .informational
        alert.addButton(withTitle: "OK")
        alert.addButton(withTitle: "Copy Link")
        alert.beginSheetModal(for: window) { response in
            guard response == .alertSecondButtonReturn else {
                return
            }
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(url.absoluteString, forType: .string)
        }
    }

    private func configureDocumentView() {
        pdfView.delegate = self
        pdfView.displayMode = .singlePageContinuous
        pdfView.displayDirection = .vertical
        pdfView.displaysPageBreaks = true
        pdfView.pageShadowsEnabled = true
        pdfView.autoScales = true
        pdfView.interpolationQuality = .high
        pdfView.animations = ["scaleFactor": CABasicAnimation()]
        sidebar.material = .sidebar
        sidebar.blendingMode = .behindWindow
        sidebar.state = .followsWindowActiveState
        configureSidebarViews()

        let sidebarController = NSViewController()
        sidebarController.view = sidebar
        let sidebarItem = NSSplitViewItem(sidebarWithViewController: sidebarController)
        sidebarItem.minimumThickness = 170
        sidebarItem.maximumThickness = 260
        sidebarItem.holdingPriority = .defaultHigh

        let canvasController = NSViewController()
        let canvas = NSView()
        let searchView = documentSearch.view
        configureActionBar()
        configureCompareAndRedactionViews()

        documentSearch.onMatchesChanged = { [weak self] matches, activeIndex in
            self?.updateSearchMatches(matches, activeIndex: activeIndex)
        }

        canvas.addSubview(searchView)
        canvas.addSubview(actionBarContainer)
        canvas.addSubview(primaryContainer)
        let trailingToCanvas = primaryContainer.trailingAnchor.constraint(equalTo: canvas.trailingAnchor)
        primaryTrailingToCanvas = trailingToCanvas
        NSLayoutConstraint.activate([
            searchView.topAnchor.constraint(equalTo: canvas.safeAreaLayoutGuide.topAnchor),
            searchView.leadingAnchor.constraint(equalTo: canvas.leadingAnchor),
            searchView.trailingAnchor.constraint(equalTo: canvas.trailingAnchor),
            actionBarContainer.topAnchor.constraint(equalTo: searchView.bottomAnchor),
            actionBarContainer.leadingAnchor.constraint(equalTo: canvas.leadingAnchor),
            actionBarContainer.trailingAnchor.constraint(equalTo: canvas.trailingAnchor),
            primaryContainer.topAnchor.constraint(equalTo: actionBarContainer.bottomAnchor),
            primaryContainer.leadingAnchor.constraint(equalTo: canvas.leadingAnchor),
            trailingToCanvas,
            primaryContainer.bottomAnchor.constraint(equalTo: canvas.bottomAnchor),
        ])
        canvasController.view = canvas
        let canvasItem = NSSplitViewItem(viewController: canvasController)
        canvasItem.minimumThickness = 480

        splitViewController.splitView.dividerStyle = .thin
        splitViewController.addSplitViewItem(sidebarItem)
        splitViewController.addSplitViewItem(canvasItem)
        window?.contentViewController = splitViewController
    }

    private func configureActionBar() {
        actionBarContainer.translatesAutoresizingMaskIntoConstraints = false
        actionBarContainer.isHidden = true
        let h = actionBarContainer.heightAnchor.constraint(equalToConstant: 0)
        h.isActive = true
        actionBarHeight = h

        formFillButton.bezelStyle = .rounded
        formFillButton.controlSize = .small
        formFillButton.target = self
        formFillButton.action = #selector(toggleFormFillMode(_:))

        saveFormButton.bezelStyle = .rounded
        saveFormButton.controlSize = .small
        saveFormButton.keyEquivalent = ""
        saveFormButton.target = self
        saveFormButton.action = #selector(saveDocument(_:))

        signatureStatusField.font = .systemFont(ofSize: 12, weight: .medium)
        signatureStatusField.lineBreakMode = .byTruncatingTail
        signatureDetailsButton.bezelStyle = .rounded
        signatureDetailsButton.controlSize = .small
        signatureDetailsButton.target = self
        signatureDetailsButton.action = #selector(showSignatureDetails(_:))

        redactStatusField.font = .systemFont(ofSize: 12, weight: .medium)
        redactStatusField.textColor = .systemRed
        redactClearButton.bezelStyle = .rounded
        redactClearButton.controlSize = .small
        redactClearButton.target = self
        redactClearButton.action = #selector(clearRedactions(_:))
        redactApplyButton.bezelStyle = .rounded
        redactApplyButton.controlSize = .small
        redactApplyButton.contentTintColor = .systemRed
        redactApplyButton.target = self
        redactApplyButton.action = #selector(applyRedactions(_:))

        compareLabelField.font = .systemFont(ofSize: 12, weight: .medium)
        compareLabelField.lineBreakMode = .byTruncatingTail
        compareDiffButton.bezelStyle = .rounded
        compareDiffButton.controlSize = .small
        compareDiffButton.target = self
        compareDiffButton.action = #selector(toggleVisualDiffOverlay(_:))
        compareCloseButton.bezelStyle = .rounded
        compareCloseButton.controlSize = .small
        compareCloseButton.target = self
        compareCloseButton.action = #selector(closeCompare(_:))

        actionBar.orientation = .horizontal
        actionBar.alignment = .centerY
        actionBar.spacing = 8
        actionBar.translatesAutoresizingMaskIntoConstraints = false
        actionBarContainer.addSubview(actionBar)
        NSLayoutConstraint.activate([
            actionBar.leadingAnchor.constraint(equalTo: actionBarContainer.leadingAnchor, constant: 12),
            actionBar.trailingAnchor.constraint(equalTo: actionBarContainer.trailingAnchor, constant: -12),
            actionBar.centerYAnchor.constraint(equalTo: actionBarContainer.centerYAnchor),
        ])
    }

    private func configureCompareAndRedactionViews() {
        primaryContainer.translatesAutoresizingMaskIntoConstraints = false
        pdfView.translatesAutoresizingMaskIntoConstraints = false
        redactionOverlay.translatesAutoresizingMaskIntoConstraints = false
        redactionOverlay.pdfView = pdfView
        redactionOverlay.isHidden = true
        redactionOverlay.onAddRegion = { [weak self] region in
            self?.redactionRegions.append(region)
            self?.redactionOverlay.regions = self?.redactionRegions ?? []
            self?.refreshActionBar()
        }
        primaryContainer.addSubview(pdfView)
        primaryContainer.addSubview(redactionOverlay)
        NSLayoutConstraint.activate([
            pdfView.topAnchor.constraint(equalTo: primaryContainer.topAnchor),
            pdfView.leadingAnchor.constraint(equalTo: primaryContainer.leadingAnchor),
            pdfView.trailingAnchor.constraint(equalTo: primaryContainer.trailingAnchor),
            pdfView.bottomAnchor.constraint(equalTo: primaryContainer.bottomAnchor),
            redactionOverlay.topAnchor.constraint(equalTo: primaryContainer.topAnchor),
            redactionOverlay.leadingAnchor.constraint(equalTo: primaryContainer.leadingAnchor),
            redactionOverlay.trailingAnchor.constraint(equalTo: primaryContainer.trailingAnchor),
            redactionOverlay.bottomAnchor.constraint(equalTo: primaryContainer.bottomAnchor),
        ])

        compareDivider.boxType = .separator
        compareDivider.translatesAutoresizingMaskIntoConstraints = false

        comparePDFView.displayMode = .singlePageContinuous
        comparePDFView.displayDirection = .vertical
        comparePDFView.displaysPageBreaks = true
        comparePDFView.pageShadowsEnabled = true
        comparePDFView.autoScales = true
        comparePDFView.translatesAutoresizingMaskIntoConstraints = false

        diffImageView.imageScaling = .scaleProportionallyUpOrDown
        diffImageView.translatesAutoresizingMaskIntoConstraints = false
        diffImageView.isHidden = true

        compareContainer.translatesAutoresizingMaskIntoConstraints = false
        compareContainer.isHidden = true
        compareContainer.addSubview(comparePDFView)
        compareContainer.addSubview(diffImageView)
        NSLayoutConstraint.activate([
            comparePDFView.topAnchor.constraint(equalTo: compareContainer.topAnchor),
            comparePDFView.leadingAnchor.constraint(equalTo: compareContainer.leadingAnchor),
            comparePDFView.trailingAnchor.constraint(equalTo: compareContainer.trailingAnchor),
            comparePDFView.bottomAnchor.constraint(equalTo: compareContainer.bottomAnchor),
            diffImageView.topAnchor.constraint(equalTo: compareContainer.topAnchor),
            diffImageView.leadingAnchor.constraint(equalTo: compareContainer.leadingAnchor),
            diffImageView.trailingAnchor.constraint(equalTo: compareContainer.trailingAnchor),
            diffImageView.bottomAnchor.constraint(equalTo: compareContainer.bottomAnchor),
        ])
    }

    private func attach(_ document: PDFDocument) {
        LaunchTrace.signposter.withIntervalSignpost("attach.document") {
            pdfView.document = document
        }
        isFormFillEnabled = false
        isRedactMode = false
        redactionRegions = []
        redactionOverlay.regions = []
        redactionOverlay.isHidden = true
        signatureDetailsText = nil
        signatureStatusField.stringValue = ""
        observeLiveScroll()
        showDocumentStart(document)
        refreshOutlineSidebar()
        scanDocumentFeatures(document)
        refreshPageStatus()
        firstVisibleInterval = LaunchTrace.signposter.beginInterval("first.visible")
    }

    private func scanDocumentFeatures(_ document: PDFDocument) {
        var widgets = 0
        var hasSignatures = false
        for i in 0..<document.pageCount {
            guard let page = document.page(at: i) else { continue }
            for ann in page.annotations where ann.type == Self.widgetAnnotationType {
                if ann.widgetFieldType == .signature {
                    hasSignatures = true
                } else {
                    widgets += 1
                }
            }
        }
        formWidgetCount = widgets
        refreshActionBar()
        if hasSignatures, let url = document.documentURL {
            verifySignatures(at: url)
        }
    }

    private func refreshActionBar() {
        actionBar.arrangedSubviews.forEach { actionBar.removeArrangedSubview($0); $0.removeFromSuperview() }
        var views: [NSView] = []
        if formWidgetCount > 0 {
            formFillButton.title = isFormFillEnabled ? "Done Filling" : "Fill Form (\(formWidgetCount))"
            views.append(formFillButton)
            if isFormFillEnabled {
                views.append(saveFormButton)
            }
        }
        if !signatureStatusField.stringValue.isEmpty {
            views.append(signatureStatusField)
            if signatureDetailsText != nil {
                views.append(signatureDetailsButton)
            }
        }
        if isRedactMode {
            let n = redactionRegions.count
            redactStatusField.stringValue = n == 0 ? "Drag on page to mark redactions" : "\(n) region\(n == 1 ? "" : "s") marked"
            redactClearButton.isEnabled = n > 0
            redactApplyButton.isEnabled = n > 0
            views.append(redactStatusField)
            views.append(redactClearButton)
            views.append(redactApplyButton)
        }
        if let url = compareURL {
            compareLabelField.stringValue = "Comparing: \(url.lastPathComponent)"
            compareDiffButton.title = showingDiffOverlay ? "Side by Side" : "Visual Diff"
            views.append(compareLabelField)
            views.append(compareDiffButton)
            views.append(compareCloseButton)
        }
        if views.isEmpty {
            actionBarContainer.isHidden = true
            actionBarHeight?.constant = 0
            return
        }
        for v in views { actionBar.addArrangedSubview(v) }
        actionBar.addArrangedSubview(NSView())
        actionBarContainer.isHidden = false
        actionBarHeight?.constant = 34
    }

    // MARK: Opt-in Form Fill + Save

    @objc func toggleFormFillMode(_: NSObject?) {
        guard let document = pdfView.document, formWidgetCount > 0 else { return }
        isFormFillEnabled.toggle()
        for i in 0..<document.pageCount {
            guard let page = document.page(at: i) else { continue }
            for ann in page.annotations where ann.type == Self.widgetAnnotationType && ann.widgetFieldType != .signature {
                ann.isReadOnly = !isFormFillEnabled
            }
        }
        refreshActionBar()
    }

    @objc func saveDocument(_: NSObject?) {
        guard let document = pdfView.document else { return }
        guard let url = document.documentURL else {
            saveDocumentAs(nil)
            return
        }
        if !document.write(to: url) {
            presentAlert(title: "Could Not Save", message: "Unable to write \(url.lastPathComponent).")
        }
    }

    @objc func saveDocumentAs(_: NSObject?) {
        guard let document = pdfView.document, let window else { return }
        let panel = NSSavePanel()
        panel.allowedContentTypes = [.pdf]
        panel.nameFieldStringValue = document.documentURL?.lastPathComponent ?? "Document.pdf"
        panel.beginSheetModal(for: window) { [weak self] response in
            guard response == .OK, let dest = panel.url else { return }
            if !document.write(to: dest) {
                self?.presentAlert(title: "Could Not Save", message: "Unable to write \(dest.lastPathComponent).")
            }
        }
    }

    // MARK: PKCS#12 Verify & Sign

    private func verifySignatures(at url: URL) {
        guard FileManager.default.isExecutableFile(atPath: Self.cliExecutable.path) else { return }
        signatureStatusField.stringValue = "Verifying signature…"
        signatureStatusField.textColor = .secondaryLabelColor
        refreshActionBar()
        Task.detached { [weak self] in
            let (status, data, _) = Self.runCLI(args: ["--agent", "security", "verify", url.path], env: [:])
            await MainActor.run {
                guard let self, self.pdfView.document?.documentURL == url else { return }
                guard status == 0, let decoded = try? JSONDecoder().decode(VerifyResponse.self, from: data), decoded.ok else {
                    self.signatureStatusField.stringValue = "Signature verification failed"
                    self.signatureStatusField.textColor = .systemOrange
                    self.refreshActionBar()
                    return
                }
                let sigs = decoded.signatures ?? []
                if sigs.isEmpty {
                    self.signatureStatusField.stringValue = ""
                    self.signatureDetailsText = nil
                    self.refreshActionBar()
                    return
                }
                let allIntact = sigs.allSatisfy { ($0.valid ?? $0.intact) == true }
                let allTrusted = sigs.allSatisfy { $0.trusted == true }
                let firstSigner = sigs.first?.signer ?? sigs.first?.field ?? "Signer"
                if allIntact && allTrusted {
                    self.signatureStatusField.stringValue = "Signature valid — \(firstSigner)"
                    self.signatureStatusField.textColor = .systemGreen
                } else if allIntact {
                    self.signatureStatusField.stringValue = "Signature intact (untrusted root) — \(firstSigner)"
                    self.signatureStatusField.textColor = .systemOrange
                } else {
                    self.signatureStatusField.stringValue = "Signature invalid — \(firstSigner)"
                    self.signatureStatusField.textColor = .systemRed
                }
                self.signatureDetailsText = sigs.enumerated().map { idx, s in
                    let name = s.signer ?? s.field ?? "Signature \(idx + 1)"
                    let intact = (s.valid ?? s.intact) == true ? "Intact" : "Invalid"
                    let trust = s.trusted == true ? "Trusted" : "Untrusted"
                    return "\(name): \(intact), \(trust)"
                }.joined(separator: "\n")
                self.refreshActionBar()
            }
        }
    }

    @objc private func showSignatureDetails(_: NSObject?) {
        guard let details = signatureDetailsText else { return }
        presentAlert(title: "Signature Verification", message: details)
    }

    @objc func presentSignSheet(_: NSObject?) {
        guard let url = pdfView.document?.documentURL, let window else { return }
        let sheet = NSAlert()
        sheet.messageText = "Sign with PKCS#12"
        sheet.addButton(withTitle: "Sign and Save…")
        sheet.addButton(withTitle: "Cancel")

        let p12Field = NSTextField(frame: NSRect(x: 0, y: 0, width: 260, height: 22))
        p12Field.placeholderString = "/path/to/identity.p12"
        let browseBtn = NSButton(title: "Choose…", target: nil, action: nil)
        browseBtn.bezelStyle = .rounded
        browseBtn.controlSize = .small
        let passField = NSSecureTextField(frame: NSRect(x: 0, y: 0, width: 320, height: 22))
        passField.placeholderString = "Certificate password"
        let reasonField = NSTextField(frame: NSRect(x: 0, y: 0, width: 320, height: 22))
        reasonField.placeholderString = "Reason (optional)"

        let p12Row = NSStackView(views: [p12Field, browseBtn])
        p12Row.orientation = .horizontal
        p12Row.spacing = 6
        let stack = NSStackView(views: [
            NSTextField(labelWithString: "Certificate (.p12 / .pfx)"),
            p12Row,
            NSTextField(labelWithString: "Password"),
            passField,
            NSTextField(labelWithString: "Reason"),
            reasonField,
        ])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 6
        stack.frame = NSRect(x: 0, y: 0, width: 340, height: 150)

        let helper = ClosureTarget {
            let open = NSOpenPanel()
            open.canChooseDirectories = false
            open.allowsMultipleSelection = false
            if open.runModal() == .OK, let picked = open.url {
                p12Field.stringValue = picked.path
            }
        }
        browseBtn.target = helper
        browseBtn.action = #selector(ClosureTarget.invoke)
        objc_setAssociatedObject(sheet, "p12Helper", helper, .OBJC_ASSOCIATION_RETAIN)

        sheet.accessoryView = stack
        sheet.beginSheetModal(for: window) { [weak self] response in
            guard response == .alertFirstButtonReturn else { return }
            let p12Path = p12Field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !p12Path.isEmpty else { return }
            let password = passField.stringValue
            let reason = reasonField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            let save = NSSavePanel()
            save.allowedContentTypes = [.pdf]
            save.nameFieldStringValue = url.deletingPathExtension().lastPathComponent + "-signed.pdf"
            save.beginSheetModal(for: window) { [weak self] saveResp in
                guard saveResp == .OK, let dest = save.url else { return }
                self?.executeSign(source: url, p12Path: p12Path, password: password, reason: reason, output: dest)
            }
        }
    }

    private func executeSign(source: URL, p12Path: String, password: String, reason: String, output: URL) {
        var args = ["--agent", "security", "sign", source.path, "--p12", p12Path, "-o", output.path]
        var env: [String: String] = [:]
        if !password.isEmpty {
            args.append(contentsOf: ["--password-env", "PDF_GOAT_P12_PASSWORD"])
            env["PDF_GOAT_P12_PASSWORD"] = password
        }
        if !reason.isEmpty {
            args.append(contentsOf: ["--reason", reason])
        }
        Task.detached { [weak self] in
            let (status, data, stderr) = Self.runCLI(args: args, env: env)
            await MainActor.run {
                guard let self else { return }
                if status == 0, let signedDoc = PDFDocument(url: output) {
                    self.window?.representedURL = output
                    self.window?.title = output.lastPathComponent
                    self.attach(signedDoc)
                } else {
                    let msg = String(decoding: data.isEmpty ? stderr : data, as: UTF8.self)
                    self.presentAlert(title: "Signing Failed", message: msg.isEmpty ? "pdf-goat security sign failed." : msg)
                }
            }
        }
    }

    // MARK: True Stream-Stripping Redact Mode

    @objc func toggleRedactMode(_: NSObject?) {
        isRedactMode.toggle()
        redactionOverlay.isHidden = !isRedactMode
        if !isRedactMode {
            redactionRegions = []
            redactionOverlay.regions = []
        }
        refreshActionBar()
    }

    @objc private func clearRedactions(_: NSObject?) {
        redactionRegions = []
        redactionOverlay.regions = []
        refreshActionBar()
    }

    @objc private func applyRedactions(_: NSObject?) {
        guard let url = pdfView.document?.documentURL, !redactionRegions.isEmpty, let window else { return }
        let save = NSSavePanel()
        save.allowedContentTypes = [.pdf]
        save.nameFieldStringValue = url.deletingPathExtension().lastPathComponent + "-redacted.pdf"
        let regionsSnapshot = redactionRegions
        save.beginSheetModal(for: window) { [weak self] response in
            guard response == .OK, let dest = save.url else { return }
            Task.detached { [weak self] in
                guard let fileData = try? Data(contentsOf: url) else { return }
                let digest = SHA256.hash(data: fileData).map { String(format: "%02x", $0) }.joined()
                var args = ["--agent", "redact", url.path, "--if-sha256", digest, "-o", dest.path]
                for r in regionsSnapshot {
                    let rect = r.cropLocalRect
                    args.append("--region")
                    args.append(String(format: "%d:%.2f,%.2f,%.2f,%.2f", r.pageIndex + 1, rect.minX, rect.minY, rect.maxX, rect.maxY))
                }
                let (status, data, stderr) = Self.runCLI(args: args, env: [:])
                await MainActor.run {
                    guard let self else { return }
                    if status == 0, let redactedDoc = PDFDocument(url: dest) {
                        self.window?.representedURL = dest
                        self.window?.title = dest.lastPathComponent
                        self.attach(redactedDoc)
                    } else {
                        let msg = String(decoding: data.isEmpty ? stderr : data, as: UTF8.self)
                        self.presentAlert(title: "Redaction Failed", message: msg.isEmpty ? "pdf-goat redact failed." : msg)
                    }
                }
            }
        }
    }

    // MARK: Side-by-Side Visual Compare

    @objc func compareWithDocument(_: NSObject?) {
        guard let window else { return }
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.pdf]
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.prompt = "Compare"
        panel.beginSheetModal(for: window) { [weak self] response in
            guard response == .OK, let otherURL = panel.url, let otherDoc = PDFDocument(url: otherURL) else { return }
            guard let self else { return }
            self.compareURL = otherURL
            self.compareDiffPages = [:]
            self.showingDiffOverlay = false
            self.diffImageView.isHidden = true
            self.comparePDFView.isHidden = false
            self.comparePDFView.document = otherDoc
            self.setComparePaneVisible(true)
            self.syncComparePage()
            self.refreshActionBar()
        }
    }

    @objc private func closeCompare(_: NSObject?) {
        compareURL = nil
        compareDiffPages = [:]
        showingDiffOverlay = false
        comparePDFView.document = nil
        setComparePaneVisible(false)
        diffImageView.isHidden = true
        diffImageView.image = nil
        refreshActionBar()
    }

    private func setComparePaneVisible(_ visible: Bool) {
        guard let canvas = primaryContainer.superview else { return }
        if visible {
            if compareContainer.superview == nil {
                canvas.addSubview(compareDivider)
                canvas.addSubview(compareContainer)
                primaryTrailingToCanvas?.isActive = false
                compareLayoutConstraints = [
                    compareDivider.topAnchor.constraint(equalTo: actionBarContainer.bottomAnchor),
                    compareDivider.bottomAnchor.constraint(equalTo: canvas.bottomAnchor),
                    compareDivider.leadingAnchor.constraint(equalTo: primaryContainer.trailingAnchor),
                    compareDivider.widthAnchor.constraint(equalToConstant: 1),
                    compareContainer.topAnchor.constraint(equalTo: actionBarContainer.bottomAnchor),
                    compareContainer.bottomAnchor.constraint(equalTo: canvas.bottomAnchor),
                    compareContainer.leadingAnchor.constraint(equalTo: compareDivider.trailingAnchor),
                    compareContainer.trailingAnchor.constraint(equalTo: canvas.trailingAnchor),
                    compareContainer.widthAnchor.constraint(equalTo: primaryContainer.widthAnchor),
                ]
                NSLayoutConstraint.activate(compareLayoutConstraints)
            }
            compareContainer.isHidden = false
            compareDivider.isHidden = false
        } else {
            NSLayoutConstraint.deactivate(compareLayoutConstraints)
            compareLayoutConstraints = []
            compareDivider.removeFromSuperview()
            compareContainer.removeFromSuperview()
            compareContainer.isHidden = true
            primaryTrailingToCanvas?.isActive = true
        }
    }

    @objc private func toggleVisualDiffOverlay(_: NSObject?) {
        guard let left = pdfView.document?.documentURL, let right = compareURL else { return }
        showingDiffOverlay.toggle()
        if !showingDiffOverlay {
            diffImageView.isHidden = true
            comparePDFView.isHidden = false
            refreshActionBar()
            return
        }
        comparePDFView.isHidden = true
        diffImageView.isHidden = false
        refreshActionBar()
        if !compareDiffPages.isEmpty {
            updateDiffOverlayImage()
            return
        }
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent("pdf-goat-diff-\(UUID().uuidString)")
        Task.detached { [weak self] in
            let (status, data, _) = Self.runCLI(
                args: ["--agent", "compare", "visual", left.path, right.path, "--dpi", "100", "-o", tempDir.path],
                env: [:]
            )
            var mapped: [Int: URL] = [:]
            if status == 0,
               let decoded = try? JSONDecoder().decode(CompareVisualResponse.self, from: data),
               let outputs = decoded.outputs {
                for (i, path) in outputs.enumerated() {
                    mapped[i] = URL(fileURLWithPath: path)
                }
            }
            await MainActor.run {
                guard let self else { return }
                self.compareDiffPages = mapped
                self.updateDiffOverlayImage()
            }
        }
    }

    private func updateDiffOverlayImage() {
        guard showingDiffOverlay, let doc = pdfView.document,
              let page = logicalPage(in: doc) ?? pdfView.currentPage else { return }
        let idx = doc.index(for: page)
        if let imgURL = compareDiffPages[idx] {
            diffImageView.image = NSImage(contentsOf: imgURL)
        }
    }

    private func syncComparePage() {
        guard !compareContainer.isHidden, !syncingCompareScroll,
              let doc = pdfView.document, let other = comparePDFView.document,
              let current = logicalPage(in: doc) ?? pdfView.currentPage else { return }
        let idx = min(doc.index(for: current), max(0, other.pageCount - 1))
        if let target = other.page(at: idx) {
            syncingCompareScroll = true
            comparePDFView.go(to: target)
            syncingCompareScroll = false
        }
    }

    private func syncCompareScrollPosition() {
        guard !compareContainer.isHidden, !syncingCompareScroll,
              let leftScroll = pdfView.documentView?.enclosingScrollView,
              let rightScroll = comparePDFView.documentView?.enclosingScrollView else { return }
        syncingCompareScroll = true
        let leftBounds = leftScroll.contentView.bounds
        let leftHeight = max(1, (pdfView.documentView?.bounds.height ?? 1) - leftBounds.height)
        let rightHeight = max(1, (comparePDFView.documentView?.bounds.height ?? 1) - rightScroll.contentView.bounds.height)
        let ratio = min(1, max(0, leftBounds.origin.y / leftHeight))
        rightScroll.contentView.scroll(to: NSPoint(x: 0, y: ratio * rightHeight))
        rightScroll.reflectScrolledClipView(rightScroll.contentView)
        syncingCompareScroll = false
    }

    private func presentAlert(title: String, message: String) {
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = message
        alert.addButton(withTitle: "OK")
        if let window {
            alert.beginSheetModal(for: window)
        } else {
            alert.runModal()
        }
    }

    nonisolated private static func runCLI(args: [String], env: [String: String]) -> (Int32, Data, Data) {
        let proc = Process()
        proc.executableURL = cliExecutable
        proc.arguments = args
        var fullEnv = ProcessInfo.processInfo.environment
        for (k, v) in env { fullEnv[k] = v }
        proc.environment = fullEnv
        let out = Pipe()
        let err = Pipe()
        proc.standardOutput = out
        proc.standardError = err
        do {
            try proc.run()
        } catch {
            return (1, Data(), Data(error.localizedDescription.utf8))
        }
        let outData = out.fileHandleForReading.readDataToEndOfFile()
        let errData = err.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        return (proc.terminationStatus, outData, errData)
    }

    private func configureSidebarViews() {
        sidebarMode.selectedSegment = 0
        sidebarMode.segmentStyle = .rounded
        sidebarMode.target = self
        sidebarMode.action = #selector(sidebarModeChanged(_:))
        sidebarMode.setAccessibilityLabel("Sidebar view")
        sidebarMode.translatesAutoresizingMaskIntoConstraints = false
        sidebarMode.isHidden = true

        sidebarContent.translatesAutoresizingMaskIntoConstraints = false

        let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("OutlineTitle"))
        column.isEditable = false
        column.resizingMask = .autoresizingMask
        outlineTableView.addTableColumn(column)
        outlineTableView.headerView = nil
        outlineTableView.style = .sourceList
        outlineTableView.backgroundColor = .clear
        outlineTableView.rowSizeStyle = .default
        outlineTableView.dataSource = self
        outlineTableView.delegate = self
        outlineTableView.target = self
        outlineTableView.action = #selector(outlineRowClicked(_:))

        outlineScrollView.documentView = outlineTableView
        outlineScrollView.drawsBackground = false
        outlineScrollView.hasVerticalScroller = true
        outlineScrollView.autohidesScrollers = true
        outlineScrollView.borderType = .noBorder
        outlineScrollView.translatesAutoresizingMaskIntoConstraints = false
        outlineScrollView.isHidden = true

        let matchCol = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("MatchSnippet"))
        matchCol.isEditable = false
        matchCol.resizingMask = .autoresizingMask
        matchesTableView.addTableColumn(matchCol)
        matchesTableView.headerView = nil
        matchesTableView.style = .sourceList
        matchesTableView.backgroundColor = .clear
        matchesTableView.rowHeight = 52
        matchesTableView.dataSource = self
        matchesTableView.delegate = self
        matchesTableView.target = self
        matchesTableView.action = #selector(matchRowClicked(_:))

        matchesScrollView.documentView = matchesTableView
        matchesScrollView.drawsBackground = false
        matchesScrollView.hasVerticalScroller = true
        matchesScrollView.autohidesScrollers = true
        matchesScrollView.borderType = .noBorder
        matchesScrollView.translatesAutoresizingMaskIntoConstraints = false
        matchesScrollView.isHidden = true

        sidebar.addSubview(sidebarMode)
        sidebar.addSubview(sidebarContent)
        sidebarContent.addSubview(outlineScrollView)
        sidebarContent.addSubview(matchesScrollView)

        let topToMode = sidebarContent.topAnchor.constraint(equalTo: sidebarMode.bottomAnchor, constant: 8)
        let topToEdge = sidebarContent.topAnchor.constraint(equalTo: sidebar.safeAreaLayoutGuide.topAnchor, constant: 8)
        sidebarContentTopToMode = topToMode
        sidebarContentTopToEdge = topToEdge

        NSLayoutConstraint.activate([
            sidebarMode.topAnchor.constraint(equalTo: sidebar.safeAreaLayoutGuide.topAnchor, constant: 8),
            sidebarMode.leadingAnchor.constraint(equalTo: sidebar.leadingAnchor, constant: 8),
            sidebarMode.trailingAnchor.constraint(equalTo: sidebar.trailingAnchor, constant: -8),
            topToEdge,
            sidebarContent.leadingAnchor.constraint(equalTo: sidebar.leadingAnchor, constant: 8),
            sidebarContent.trailingAnchor.constraint(equalTo: sidebar.trailingAnchor, constant: -8),
            sidebarContent.bottomAnchor.constraint(equalTo: sidebar.bottomAnchor, constant: -8),
            outlineScrollView.leadingAnchor.constraint(equalTo: sidebarContent.leadingAnchor),
            outlineScrollView.trailingAnchor.constraint(equalTo: sidebarContent.trailingAnchor),
            outlineScrollView.topAnchor.constraint(equalTo: sidebarContent.topAnchor),
            outlineScrollView.bottomAnchor.constraint(equalTo: sidebarContent.bottomAnchor),
            matchesScrollView.leadingAnchor.constraint(equalTo: sidebarContent.leadingAnchor),
            matchesScrollView.trailingAnchor.constraint(equalTo: sidebarContent.trailingAnchor),
            matchesScrollView.topAnchor.constraint(equalTo: sidebarContent.topAnchor),
            matchesScrollView.bottomAnchor.constraint(equalTo: sidebarContent.bottomAnchor),
        ])
    }

    private func collectOutlineEntries(from root: PDFOutline, depth: Int, into entries: inout [OutlineEntry]) {
        for index in 0..<root.numberOfChildren {
            guard let child = root.child(at: index) else {
                continue
            }
            entries.append(OutlineEntry(outline: child, depth: depth))
            if child.numberOfChildren > 0 {
                collectOutlineEntries(from: child, depth: depth + 1, into: &entries)
            }
        }
    }

    private func refreshOutlineSidebar() {
        var collected: [OutlineEntry] = []
        if let root = pdfView.document?.outlineRoot {
            collectOutlineEntries(from: root, depth: 0, into: &collected)
        }
        outlineEntries = collected
        outlineTableView.reloadData()
        rebuildSidebarSegments(prefer: nil)
    }

    private func updateSearchMatches(_ matches: [SearchMatch], activeIndex: Int) {
        let hadMatches = !searchMatches.isEmpty
        searchMatches = matches
        matchesTableView.reloadData()
        rebuildSidebarSegments(prefer: !matches.isEmpty && !hadMatches ? "Matches" : nil)
        if activeIndex >= 0, activeIndex < matches.count {
            matchesTableView.selectRowIndexes(IndexSet(integer: activeIndex), byExtendingSelection: false)
            matchesTableView.scrollRowToVisible(activeIndex)
        }
    }

    private func rebuildSidebarSegments(prefer: String?) {
        let previousTitle = sidebarSegments.indices.contains(sidebarMode.selectedSegment)
            ? sidebarSegments[sidebarMode.selectedSegment]
            : "Thumbnails"
        var next = ["Thumbnails"]
        if !outlineEntries.isEmpty { next.append("Contents") }
        if !searchMatches.isEmpty { next.append("Matches") }
        sidebarSegments = next
        let showBar = next.count > 1
        sidebarMode.segmentCount = next.count
        for (idx, title) in next.enumerated() {
            sidebarMode.setLabel(title, forSegment: idx)
        }
        let target = prefer ?? previousTitle
        sidebarMode.selectedSegment = next.firstIndex(of: target) ?? 0
        sidebarMode.isHidden = !showBar
        sidebarContentTopToMode?.isActive = showBar
        sidebarContentTopToEdge?.isActive = !showBar
        updateSidebarVisibility()
    }

    @objc private func sidebarModeChanged(_: NSObject?) {
        updateSidebarVisibility()
    }

    private func updateSidebarVisibility() {
        let selected = sidebarSegments.indices.contains(sidebarMode.selectedSegment)
            ? sidebarSegments[sidebarMode.selectedSegment]
            : "Thumbnails"
        let showingContents = selected == "Contents"
        let showingMatches = selected == "Matches"
        outlineScrollView.isHidden = !showingContents
        matchesScrollView.isHidden = !showingMatches
        thumbnailView?.isHidden = showingContents || showingMatches
    }

    @objc private func matchRowClicked(_: NSObject?) {
        let row = matchesTableView.clickedRow >= 0 ? matchesTableView.clickedRow : matchesTableView.selectedRow
        guard row >= 0, row < searchMatches.count else { return }
        documentSearch.selectMatch(at: row)
    }

    @objc private func outlineRowClicked(_: NSObject?) {
        let row = outlineTableView.clickedRow >= 0 ? outlineTableView.clickedRow : outlineTableView.selectedRow
        guard row >= 0, row < outlineEntries.count else {
            return
        }
        let outline = outlineEntries[row].outline
        if let destination = outline.destination {
            if let page = destination.page {
                preferredNavigationPageIndex = pdfView.document?.index(for: page)
            }
            pdfView.go(to: destination)
        } else if let action = outline.action as? PDFActionGoTo {
            if let page = action.destination.page {
                preferredNavigationPageIndex = pdfView.document?.index(for: page)
            }
            pdfView.go(to: action.destination)
        }
    }

    func numberOfRows(in tableView: NSTableView) -> Int {
        if tableView === matchesTableView {
            return searchMatches.count
        }
        return outlineEntries.count
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        if tableView === matchesTableView {
            guard row >= 0, row < searchMatches.count else { return nil }
            let match = searchMatches[row]
            let identifier = NSUserInterfaceItemIdentifier("MatchCell")
            let cell = (tableView.makeView(withIdentifier: identifier, owner: self) as? NSTableCellView) ?? {
                let cell = NSTableCellView()
                cell.identifier = identifier
                let header = NSTextField(labelWithString: "")
                header.font = .monospacedDigitSystemFont(ofSize: 10, weight: .semibold)
                header.textColor = .secondaryLabelColor
                header.translatesAutoresizingMaskIntoConstraints = false
                let snippet = NSTextField(wrappingLabelWithString: "")
                snippet.font = .systemFont(ofSize: 11)
                snippet.maximumNumberOfLines = 2
                snippet.lineBreakMode = .byTruncatingTail
                snippet.translatesAutoresizingMaskIntoConstraints = false
                cell.addSubview(header)
                cell.addSubview(snippet)
                cell.textField = snippet
                header.tag = 101
                NSLayoutConstraint.activate([
                    header.topAnchor.constraint(equalTo: cell.topAnchor, constant: 4),
                    header.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 6),
                    header.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -6),
                    snippet.topAnchor.constraint(equalTo: header.bottomAnchor, constant: 2),
                    snippet.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 6),
                    snippet.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -6),
                ])
                return cell
            }()
            if let header = cell.viewWithTag(101) as? NSTextField {
                if let score = match.score {
                    header.stringValue = String(format: "Page %d   %.0f%%", match.page, max(0, min(1, score)) * 100)
                } else {
                    header.stringValue = "Page \(match.page)"
                }
            }
            cell.textField?.stringValue = match.text
            return cell
        }
        guard row >= 0, row < outlineEntries.count else {
            return nil
        }
        let entry = outlineEntries[row]
        let identifier = NSUserInterfaceItemIdentifier("OutlineCell")
        let cell = (tableView.makeView(withIdentifier: identifier, owner: self) as? NSTableCellView) ?? {
            let cell = NSTableCellView()
            cell.identifier = identifier
            let label = NSTextField(labelWithString: "")
            label.lineBreakMode = .byTruncatingTail
            label.translatesAutoresizingMaskIntoConstraints = false
            cell.addSubview(label)
            cell.textField = label
            NSLayoutConstraint.activate([
                label.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 4),
                label.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -4),
                label.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
            ])
            return cell
        }()
        let indent = String(repeating: "  ", count: min(entry.depth, 6))
        cell.textField?.stringValue = indent + (entry.outline.label ?? "")
        return cell
    }

    private func showDocumentStart(_ document: PDFDocument) {
        guard let first = document.page(at: 0) else {
            return
        }
        navigate(to: first)
    }

    private func finishFirstLayout() {
        observeLiveScroll()
        makeVisibleAnnotationsReadOnly()
        linkThumbnailSidebar()
    }

    func linkThumbnailSidebar() {
        guard thumbnailView == nil else {
            return
        }
        let interval = LaunchTrace.signposter.beginInterval("sidebar.ready")
        let thumbnails = PDFThumbnailView()
        thumbnails.thumbnailSize = NSSize(width: 100, height: 130)
        thumbnails.maximumNumberOfColumns = 1
        thumbnails.allowsDragging = false
        thumbnails.allowsMultipleSelection = false
        thumbnails.backgroundColor = .clear
        thumbnails.translatesAutoresizingMaskIntoConstraints = false
        sidebarContent.addSubview(thumbnails)

        NSLayoutConstraint.activate([
            thumbnails.leadingAnchor.constraint(equalTo: sidebarContent.leadingAnchor),
            thumbnails.trailingAnchor.constraint(equalTo: sidebarContent.trailingAnchor),
            thumbnails.topAnchor.constraint(equalTo: sidebarContent.topAnchor),
            thumbnails.bottomAnchor.constraint(equalTo: sidebarContent.bottomAnchor),
        ])

        thumbnails.pdfView = pdfView
        thumbnailView = thumbnails
        updateSidebarVisibility()
        LaunchTrace.signposter.endInterval("sidebar.ready", interval)
    }

    private func configureToolbar() {
        let toolbar = NSToolbar(identifier: "PDFGoat.DocumentToolbar")
        toolbar.delegate = self
        toolbar.displayMode = .iconOnly
        toolbar.centeredItemIdentifiers = [.pageStatus]
        window?.toolbar = toolbar
        window?.toolbarStyle = .unified
    }

    private func observePageChanges() {
        NotificationCenter.default.addObserver(
            self, selector: #selector(documentWindowWillClose(_:)),
            name: NSWindow.willCloseNotification, object: window
        )
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(pageChanged(_:)),
            name: .PDFViewPageChanged,
            object: pdfView
        )
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(visiblePagesChanged(_:)),
            name: .PDFViewVisiblePagesChanged,
            object: pdfView
        )
    }

    /// PDFKit builds the scroll view while the document is attached and keeps
    /// it, so the wiring runs there and re-asserts itself by clip-view
    /// identity. Waiting for the first-layout notification instead leaves the
    /// first scroll of a session unobserved.
    private func observeLiveScroll() {
        guard let scrollView = pdfView.documentView?.enclosingScrollView,
              scrollView.contentView !== observedClipView else {
            return
        }
        let clipView = scrollView.contentView
        observedClipView = clipView
        clipView.postsBoundsChangedNotifications = true
        // A replaced clip view leaves the earlier registrations in place, and
        // the scroll view keeps its own, so drop all three before re-adding.
        NotificationCenter.default.removeObserver(
            self,
            name: NSView.boundsDidChangeNotification,
            object: nil
        )
        NotificationCenter.default.removeObserver(
            self,
            name: NSScrollView.willStartLiveScrollNotification,
            object: nil
        )
        NotificationCenter.default.removeObserver(
            self,
            name: NSScrollView.didEndLiveScrollNotification,
            object: nil
        )
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(scrollBoundsChanged(_:)),
            name: NSView.boundsDidChangeNotification,
            object: clipView
        )
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(liveScrollStarted(_:)),
            name: NSScrollView.willStartLiveScrollNotification,
            object: scrollView
        )
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(liveScrollEnded(_:)),
            name: NSScrollView.didEndLiveScrollNotification,
            object: scrollView
        )
    }

    private func makeVisibleAnnotationsReadOnly() {
        for page in pdfView.visiblePages {
            for annotation in page.annotations
            where annotation.type == Self.widgetAnnotationType && !annotation.isReadOnly {
                annotation.isReadOnly = true
            }
        }
    }

    private func pageStatusStrings(for document: PDFDocument) -> (number: String, suffix: String) {
        guard let page = logicalPage(in: document) else {
            return ("", "of \(document.pageCount)")
        }
        let number = document.index(for: page) + 1
        let label = page.label?.trimmingCharacters(in: .whitespacesAndNewlines)
        let suffix = if let label, !label.isEmpty, label != String(number) {
            "of \(document.pageCount) (\(label))"
        } else {
            "of \(document.pageCount)"
        }
        return (String(number), suffix)
    }

    private func writePageStatus(updatesEditor: Bool) {
        guard let document = pdfView.document, let pageField, let pageSuffixField else {
            return
        }
        let (number, suffix) = pageStatusStrings(for: document)
        pageField.stringValue = number
        if updatesEditor {
            pageField.currentEditor()?.string = number
        }
        pageSuffixField.stringValue = suffix
    }

    private func refreshPageStatus(updatesEditor: Bool = false) {
        writePageStatus(updatesEditor: updatesEditor)
        window?.toolbar?.validateVisibleItems()
    }

    private func pageFieldDidBecomeFirstResponder() {
        pageFieldRequest = nil
        refreshPageStatus()
    }

    func controlTextDidEndEditing(_ obj: Notification) {
        guard (obj.object as? NSTextField) === pageField else {
            return
        }
        let movement = obj.userInfo?[NSText.movementUserInfoKey] as? Int
        if movement == NSTextMovement.cancel.rawValue {
            pageFieldRequest = nil
            refreshPageStatus(updatesEditor: true)
            return
        }
        commitPageField(moveFocusToPDFView: movement == NSTextMovement.return.rawValue)
    }

    func controlTextDidChange(_ obj: Notification) {
        guard let pageField, (obj.object as? NSTextField) === pageField else {
            return
        }
        pageFieldRequest = pageField.currentEditor()?.string
    }

    private func commitPageField(moveFocusToPDFView: Bool) {
        if moveFocusToPDFView {
            window?.makeFirstResponder(pdfView)
        }
        guard pdfView.document != nil else {
            pageFieldRequest = nil
            return
        }

        let request = pageFieldRequest
        pageFieldRequest = nil
        if
            let request,
            let requested = Int(request.trimmingCharacters(in: .whitespacesAndNewlines)),
            // `Int.min` parses, and `Int.min - 1` traps, so reject non-positive input
            // before converting to a 0-based index.
            requested > 0,
            let target = page(at: requested - 1)
        {
            navigate(to: target)
        }

        refreshPageStatus()
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        canPerform(menuItem.action)
    }

    func validateToolbarItem(_ toolbarItem: NSToolbarItem) -> Bool {
        canPerform(toolbarItem.action)
    }

    private func canPerform(_ action: Selector?) -> Bool {
        switch action {
        case #selector(previousPage(_:)):
            return canNavigate(by: -1)
        case #selector(nextPage(_:)):
            return canNavigate(by: 1)
        case #selector(historyGoBack(_:)):
            return pdfView.canGoBack
        case #selector(historyGoForward(_:)):
            return pdfView.canGoForward
        case #selector(focusPageField(_:)):
            return pageField?.window != nil
        case #selector(nextFindResult(_:)), #selector(previousFindResult(_:)):
            return documentSearch.hasResults
        case #selector(rotateRight(_:)), #selector(saveDocument(_:)), #selector(saveDocumentAs(_:)),
             #selector(presentSignSheet(_:)), #selector(toggleRedactMode(_:)), #selector(compareWithDocument(_:)):
            return pdfView.document != nil
        case #selector(toggleFormFillMode(_:)):
            return formWidgetCount > 0
        default:
            return true
        }
    }


    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [.toggleNavigator, .openDocument, .findDocument, .rotateRight, .previousPage, .pageStatus, .nextPage, .zoomOut, .zoomIn, .fitPage, .flexibleSpace]
    }

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [.toggleNavigator, .openDocument, .flexibleSpace, .previousPage, .pageStatus, .nextPage, .flexibleSpace, .findDocument, .rotateRight, .zoomOut, .zoomIn, .fitPage]
    }

    func toolbar(
        _ toolbar: NSToolbar,
        itemForItemIdentifier itemIdentifier: NSToolbarItem.Identifier,
        willBeInsertedIntoToolbar flag: Bool
    ) -> NSToolbarItem? {
        switch itemIdentifier {
        case .toggleNavigator:
            actionItem(itemIdentifier, label: "Sidebar", symbol: "sidebar.left", action: #selector(toggleSidebar(_:)))
        case .openDocument:
            actionItem(itemIdentifier, label: "Open", symbol: "folder", action: #selector(presentOpenPanel(_:)))
        case .findDocument:
            actionItem(itemIdentifier, label: "Find", symbol: "magnifyingglass", action: #selector(findWords(_:)))
        case .rotateRight:
            actionItem(itemIdentifier, label: "Rotate", symbol: "rotate.right", action: #selector(rotateRight(_:)))
        case .previousPage:
            actionItem(itemIdentifier, label: "Previous Page", symbol: "chevron.up", action: #selector(previousPage(_:)))
        case .pageStatus:
            statusItem(itemIdentifier, inserted: flag)
        case .nextPage:
            actionItem(itemIdentifier, label: "Next Page", symbol: "chevron.down", action: #selector(nextPage(_:)))
        case .zoomOut:
            actionItem(itemIdentifier, label: "Zoom Out", symbol: "minus.magnifyingglass", action: #selector(zoomOutPage(_:)))
        case .zoomIn:
            actionItem(itemIdentifier, label: "Zoom In", symbol: "plus.magnifyingglass", action: #selector(zoomInPage(_:)))
        case .fitPage:
            actionItem(itemIdentifier, label: "Fit Page", symbol: "arrow.up.left.and.arrow.down.right", action: #selector(fitPage(_:)))
        default:
            nil
        }
    }

    private func actionItem(
        _ identifier: NSToolbarItem.Identifier,
        label: String,
        symbol: String,
        action: Selector
    ) -> NSToolbarItem {
        let item = NSToolbarItem(itemIdentifier: identifier)
        item.label = label
        item.paletteLabel = label
        item.toolTip = label
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: label)
        item.target = self
        item.action = action
        return item
    }

    private func statusItem(_ identifier: NSToolbarItem.Identifier, inserted: Bool) -> NSToolbarItem {
        let field = PageField()
        field.alignment = .right
        field.bezelStyle = .roundedBezel
        field.font = .monospacedDigitSystemFont(ofSize: 12, weight: .regular)
        field.placeholderString = "Page"
        field.toolTip = "Go to Page"
        field.setAccessibilityLabel("Page number")
        field.translatesAutoresizingMaskIntoConstraints = false
        field.widthAnchor.constraint(equalToConstant: 48).isActive = true

        let suffix = NSTextField(labelWithString: "")
        suffix.font = .monospacedDigitSystemFont(ofSize: 12, weight: .regular)
        suffix.textColor = .secondaryLabelColor
        suffix.translatesAutoresizingMaskIntoConstraints = false

        let stack = NSStackView(views: [field, suffix])
        stack.orientation = .horizontal
        stack.alignment = .centerY
        stack.spacing = 4

        let item = NSToolbarItem(itemIdentifier: identifier)
        item.label = "Page"
        item.paletteLabel = "Page"
        item.view = stack

        if inserted {
            pageField = field
            pageSuffixField = suffix
            refreshPageStatus()
            field.delegate = self
            field.onBecomeFirstResponder = { [weak self] in
                self?.pageFieldDidBecomeFirstResponder()
            }
        }

        return item
    }
}

private final class ClosureTarget: NSObject {
    let action: () -> Void
    init(_ action: @escaping () -> Void) { self.action = action }
    @objc func invoke() { action() }
}

private extension NSToolbarItem.Identifier {
    static let toggleNavigator = Self("PDFGoat.toggleNavigator")
    static let openDocument = Self("PDFGoat.openDocument")
    static let findDocument = Self("PDFGoat.findDocument")
    static let rotateRight = Self("PDFGoat.rotateRight")
    static let previousPage = Self("PDFGoat.previousPage")
    static let pageStatus = Self("PDFGoat.pageStatus")
    static let nextPage = Self("PDFGoat.nextPage")
    static let zoomOut = Self("PDFGoat.zoomOut")
    static let zoomIn = Self("PDFGoat.zoomIn")
    static let fitPage = Self("PDFGoat.fitPage")
}
