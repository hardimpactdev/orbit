import SwiftUI
import UIKit

/// One feed row: its id (the diffable item), the space above it, and its SwiftUI content.
struct FeedRow {
    let id: String
    let gap: CGFloat
    /// What the row draws from (`feedSignature`): it is measured and redrawn only when this changes.
    var signature: Int = 0
    /// Timeline ids covered by this row. A fold can change its first member across pages.
    var itemIds: [String] = []
    /// The text the row draws and copies, to see when it is replaced (`ExactText.mayRespell`).
    var texts: [String] = []
    let content: @MainActor () -> AnyView
}

/// Offset from the readable top, independent of navigation bar height and rows above.
struct FeedPosition: Codable, Equatable {
    let rowId: String
    let itemId: String
    let offset: CGFloat
}

enum FeedScrollTarget: Equatable {
    case end
    case item(FeedPosition)
}

struct FeedScrollRequest: Equatable {
    let id = UUID()
    let target: FeedScrollTarget
}

/// What the feed tells the screen around it. Only the floating control reads `showsJump`, so a
/// change redraws that control and not the feed.
@MainActor @Observable
final class FeedChrome {
    var showsJump = false
    @ObservationIgnored var pinned = true
    /// Where the floating control's buttons are, in its host's coordinates.
    @ObservationIgnored var reportFloatingFrame: (CGRect) -> Void = { _ in }
}

/// The way from appended text to its one row. Each full pass over the feed says how the entries
/// still streaming are drawn; between passes the store shows a longer entry through here, and no
/// other row is built, hashed or compared.
@MainActor
final class StreamingRows {
    private(set) var threadId: String?
    fileprivate(set) weak var controller: ThreadFeedController?
    private var drawn: [String: @MainActor (FfiTimelineEntry) -> FeedRow] = [:]
    private var hidden: Set<String> = []
    /// The rows shown since the last full pass, by row id: newer than that pass's own.
    private var latest: [String: FeedRow] = [:]

    /// Starts a full pass for `threadId`.
    func begin(_ threadId: String) {
        self.threadId = threadId
        drawn.removeAll(keepingCapacity: true)
        hidden.removeAll(keepingCapacity: true)
        latest.removeAll(keepingCapacity: true)
    }

    /// `rows` of the last full pass with the text shown since. SwiftUI may hand the same rows over
    /// again without a new pass, which must not bring older text back.
    func current(_ rows: [FeedRow]) -> [FeedRow] {
        guard !latest.isEmpty else { return rows }
        return rows.map { latest[$0.id] ?? $0 }
    }

    func draw(_ entry: FfiTimelineEntry, _ row: @escaping @MainActor (FfiTimelineEntry) -> FeedRow) {
        drawn[entry.entryId] = row
    }

    /// Entries whose text shows nowhere now.
    func hide(_ entries: [FfiTimelineEntry]) {
        hidden.formUnion(entries.map(\.entryId))
    }

    /// Shows `entry`'s new text. False when only a full pass can.
    func show(_ entry: FfiTimelineEntry) -> Bool {
        if hidden.contains(entry.entryId) { return true }
        guard let controller, let row = drawn[entry.entryId]?(entry) else { return false }
        latest[row.id] = row
        return controller.update(row: row)
    }
}

/// Expansion state by row, outside the cells: a cell is reused for other rows, and a row that
/// scrolls away and back keeps how it was.
@MainActor @Observable
final class FeedExpansion {
    private var open: [String] = []
    /// A row's height changes with it: the feed measures the rows in view again.
    @ObservationIgnored var onToggle: () -> Void = {}
    func isOpen(_ key: String) -> Bool { open.contains(key) }
    func toggle(_ key: String) {
        if let index = open.firstIndex(of: key) {
            open.remove(at: index)
        } else {
            // Keep recently expanded folds across page boundaries, with a fixed memory cost.
            if open.count == 256 { open.removeFirst() }
            open.append(key)
        }
        onToggle()
    }
}

extension EnvironmentValues {
    @Entry var feedExpansion: FeedExpansion?
    /// The feed's width, so rows can size from it before any container is laid out.
    @Entry var feedWidth: CGFloat?
}

/// A user bubble's column: 90% of the feed's width less 32 pt, at the trailing edge. From the
/// feed's width when it has one, so off-screen measuring gets the same wrap as the cell.
struct UserBubbleWidth: ViewModifier {
    @Environment(\.feedWidth) private var feedWidth

    func body(content: Content) -> some View {
        if let feedWidth {
            content.frame(width: (feedWidth - 32) * 0.9, alignment: .trailing)
        } else {
            content.containerRelativeFrame(.horizontal, alignment: .trailing) { width, _ in (width - 32) * 0.9 }
        }
    }
}

/// The thread feed: a UICollectionView of SwiftUI rows, with the composer as its bottom bar.
struct ThreadFeedHost: UIViewControllerRepresentable {
    let threadId: String
    let rows: [FeedRow]
    /// Below the last row: the stack gap and end marker the SwiftUI feed had.
    let bottomPadding: CGFloat
    /// Reading an older window: the jump button shows wherever the reader is.
    let forceJump: Bool
    let hasEarlier: Bool
    let loadingEarlier: Bool
    let hasNewer: Bool
    let loadingNewer: Bool
    let hasContent: Bool
    let scrollRequest: FeedScrollRequest?
    let chrome: FeedChrome
    let streamingRows: StreamingRows
    let composerKey: Int
    let floatingKey: Int
    let composer: AnyView
    let floating: AnyView
    let onPage: (_ newer: Bool) -> Bool
    let onPosition: (_ position: FeedPosition?, _ settled: Bool) -> Void

    func makeUIViewController(context: Context) -> ThreadFeedController {
        ThreadFeedController(chrome: chrome)
    }

    func updateUIViewController(_ controller: ThreadFeedController, context: Context) {
        controller.theme = context.environment.connTheme
        streamingRows.controller = controller
        controller.onPage = onPage
        controller.onPosition = onPosition
        controller.reset(thread: threadId)
        controller.forceJump = forceJump
        let paginationTrigger = controller.updatePaginationState(
            hasEarlier: hasEarlier,
            loadingEarlier: loadingEarlier,
            hasNewer: hasNewer,
            loadingNewer: loadingNewer
        )
        controller.hasContent = hasContent
        controller.setBars(
            composer: composer,
            composerKey: composerKey,
            floating: floating,
            floatingKey: floatingKey
        )
        controller.update(rows: streamingRows.current(rows), bottomPadding: bottomPadding)
        if paginationTrigger {
            controller.continueUpwardPrefetchIfNeeded()
        }
        controller.perform(scrollRequest)
    }
}

final class ThreadFeedController: UIViewController, UICollectionViewDelegate, UIGestureRecognizerDelegate {
    let chrome: FeedChrome
    private let expansion = FeedExpansion()
    private let layout = FeedLayout()
    private lazy var collectionView = FeedCollectionView(frame: .zero, collectionViewLayout: layout)
    private var dataSource: UICollectionViewDiffableDataSource<Int, String>!
    private var rows: [String: FeedRow] = [:]
    private var order: [String] = []
    /// Each row's height at `measuredWidth`, for the signature it was measured with. Rows are
    /// measured off screen before they show, so scrolling never corrects a guessed height.
    private var measured: [String: (signature: Int, height: CGFloat)] = [:]
    /// Rows whose content changed out of view while unpinned. One with a measured height keeps it,
    /// without any SwiftUI layout, until it comes into view or the reader jumps to the end.
    private var staleOffscreen: Set<String> = []
    /// Visible cells whose redraw was deferred while the reader was actively dragging/decelerating
    /// unpinned; flushed on `settle()` or `scrollToEnd()`.
    private var deferredLive: Set<String> = []
    private var lastComposerKey: Int?
    private var lastFloatingKey: Int?
    private var measuredWidth: CGFloat = 0
    /// Lays rows out off screen at the feed's width, inside the window so it has its text size.
    private let sizer = UIHostingController(rootView: AnyView(EmptyView()))
    private var measuringScheduled = false
    private let composerHost = UIHostingController(rootView: AnyView(EmptyView()))
    private let floatingHost = UIHostingController(rootView: AnyView(EmptyView()))
    private let floatingContainer = PassthroughView()
    private let topEdge = UIView()
    private var thread: String?
    private var lastRequest: UUID?
    /// Programmatic offset corrections must not ask for a page in the opposite direction.
    private var programmatic = false
    private var applyingRows = false
    private var lastOffset: CGFloat = 0
    private var requestedOlderEdge: String?
    private var requestedNewerEdge: String?
    private var scrollingUp = false
    private var pendingScroll: FeedScrollRequest?
    private let probe = ProcessInfo.processInfo.environment["CONN_FEED_PROBE"] != nil ? FeedProbeView() : nil

    var theme = ConnTheme.resolve(for: .dark)
    var onPage: (Bool) -> Bool = { _ in false }
    var onPosition: (FeedPosition?, Bool) -> Void = { _, _ in }
    var forceJump = false {
        didSet { if forceJump { pinned = false } }
    }
    private(set) var hasEarlier = false
    private(set) var loadingEarlier = false
    private(set) var hasNewer = false
    private(set) var loadingNewer = false
    var hasContent = false

    @discardableResult
    func updatePaginationState(hasEarlier: Bool, loadingEarlier: Bool, hasNewer: Bool, loadingNewer: Bool) -> Bool {
        let finishedEarlier = self.loadingEarlier && !loadingEarlier
        let finishedNewer = self.loadingNewer && !loadingNewer
        let gainedEarlier = !self.hasEarlier && hasEarlier
        self.hasEarlier = hasEarlier
        self.loadingEarlier = loadingEarlier
        self.hasNewer = hasNewer
        self.loadingNewer = loadingNewer
        if finishedEarlier || !hasEarlier { requestedOlderEdge = nil }
        if finishedNewer || !hasNewer { requestedNewerEdge = nil }
        return gainedEarlier || finishedEarlier
    }

    func continueUpwardPrefetchIfNeeded() {
        guard !pinned, hasEarlier, !loadingEarlier, !applyingRows else { return }
        if scrollingUp || collectionView.contentOffset.y <= -collectionView.adjustedContentInset.top + 1 {
            prefetch(newer: false)
        }
    }

    /// Pinned to the end: growth keeps the end in view. A drag drops it at once; it comes back
    /// only when a scroll settles at the end.
    private var pinned = true {
        didSet { chrome.pinned = pinned }
    }

    init(chrome: FeedChrome) {
        self.chrome = chrome
        super.init(nibName: nil, bundle: nil)
        chrome.reportFloatingFrame = { [weak self] in self?.floatingContainer.interactiveFrame = $0 }
        expansion.onToggle = { [weak self] in self?.remeasureLiveRows() }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .clear

        let cv = collectionView
        cv.translatesAutoresizingMaskIntoConstraints = false
        cv.backgroundColor = .clear
        cv.contentInsetAdjustmentBehavior = .never
        cv.automaticallyAdjustsScrollIndicatorInsets = false
        cv.alwaysBounceVertical = true
        cv.keyboardDismissMode = .interactive
        cv.showsHorizontalScrollIndicator = false
        cv.delegate = self
        cv.accessibilityIdentifier = "thread.feed"
        cv.topEdgeEffect.style = .soft
        cv.bottomEdgeEffect.style = .soft
        cv.followsEnd = { [unowned self] in self.followsEnd }
        cv.didLayout = { [unowned self] in self.updateChrome() }
        layout.followsEnd = { [unowned self] in self.followsEnd }
        layout.height = { [unowned self] id in self.measured[id]?.height }
        layout.selfSized = { [unowned self] id, height in
            if let entry = self.measured[id] { self.measured[id] = (entry.signature, height) }
        }
        view.addSubview(cv)

        addChild(sizer)
        sizer.view.isHidden = true
        sizer.view.isUserInteractionEnabled = false
        sizer.safeAreaRegions = []
        view.addSubview(sizer.view)
        sizer.didMove(toParent: self)

        let registration = UICollectionView.CellRegistration<FeedCell, String> { [unowned self] cell, _, id in
            self.configure(cell, id: id)
        }
        dataSource = UICollectionViewDiffableDataSource(collectionView: cv) { cv, indexPath, id in
            cv.dequeueConfiguredReusableCell(using: registration, for: indexPath, item: id)
        }

        // A tap on the feed puts the keyboard away; links, cards and buttons still get the tap.
        let tap = UITapGestureRecognizer(target: self, action: #selector(dismissKeyboard))
        tap.cancelsTouchesInView = false
        tap.delegate = self
        cv.addGestureRecognizer(tap)

        // iOS's soft edge under the navigation bar, as the SwiftUI feed had.
        topEdge.translatesAutoresizingMaskIntoConstraints = false
        topEdge.isUserInteractionEnabled = false
        view.addSubview(topEdge)
        let topInteraction = UIScrollEdgeElementContainerInteraction()
        topInteraction.scrollView = cv
        topInteraction.edge = .top
        topEdge.addInteraction(topInteraction)

        for host in [composerHost, floatingHost] {
            addChild(host)
            host.view.backgroundColor = .clear
            host.view.translatesAutoresizingMaskIntoConstraints = false
            // The bars sit above the keyboard and home indicator already.
            host.safeAreaRegions = []
        }
        composerHost.sizingOptions = .intrinsicContentSize
        view.addSubview(composerHost.view)
        let bottomInteraction = UIScrollEdgeElementContainerInteraction()
        bottomInteraction.scrollView = cv
        bottomInteraction.edge = .bottom
        composerHost.view.addInteraction(bottomInteraction)

        floatingContainer.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(floatingContainer)
        floatingContainer.addSubview(floatingHost.view)

        NSLayoutConstraint.activate([
            cv.topAnchor.constraint(equalTo: view.topAnchor),
            cv.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            cv.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            cv.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            topEdge.topAnchor.constraint(equalTo: view.topAnchor),
            topEdge.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            topEdge.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            topEdge.bottomAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor),
            composerHost.view.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            composerHost.view.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            composerHost.view.bottomAnchor.constraint(equalTo: view.keyboardLayoutGuide.topAnchor),
            floatingContainer.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            floatingContainer.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            floatingContainer.bottomAnchor.constraint(equalTo: composerHost.view.topAnchor),
            floatingContainer.heightAnchor.constraint(equalToConstant: 64),
            floatingHost.view.topAnchor.constraint(equalTo: floatingContainer.topAnchor),
            floatingHost.view.bottomAnchor.constraint(equalTo: floatingContainer.bottomAnchor),
            floatingHost.view.leadingAnchor.constraint(equalTo: floatingContainer.leadingAnchor),
            floatingHost.view.trailingAnchor.constraint(equalTo: floatingContainer.trailingAnchor),
        ])
        composerHost.didMove(toParent: self)
        floatingHost.didMove(toParent: self)

        if let probe {
            probe.frame = CGRect(x: 0, y: 0, width: 1, height: 1)
            view.addSubview(probe)
        }
    }

    // MARK: - Updates from SwiftUI

    /// Rows handed over by full updates: each was built, hashed and compared. For tests.
    private(set) var rowsReadForTest = 0
    var framesBuiltForTest: Int { layout.framesBuilt }
    /// Rows sized in the hidden host, and rows drawn into cells. For tests.
    private(set) var hiddenSizesForTest = 0
    private(set) var cellsDrawnForTest = 0
    /// The row's height as a host that never drew it sizes it now.
    func freshHeightForTest(_ id: String) -> CGFloat? { rows[id].map(measure) }
    /// Whether a cell in view draws the row as it is now.
    func isCurrentInViewForTest(_ id: String) -> Bool {
        guard let index = order.firstIndex(of: id), let row = rows[id],
              let cell = collectionView.cellForItem(at: IndexPath(item: index, section: 0)) as? FeedCell else { return false }
        return cell.shown?.id == id && cell.shown?.signature == row.signature
    }
    func signatureForTest(_ id: String) -> Int? { rows[id]?.signature }
    var orderForTest: [String] { order }

    func reset(thread id: String) {
        guard thread != id else { return }
        let first = thread == nil
        thread = id
        requestedOlderEdge = nil
        requestedNewerEdge = nil
        scrollingUp = false
        pendingScroll = nil
        lastRequest = nil
        guard !first else { return }
        pinned = true
        programmatic = false
        measured.removeAll()
        staleOffscreen.removeAll()
        deferredLive.removeAll()
        layout.invalidateLayout()
    }

    func setBars(composer: AnyView, composerKey: Int, floating: AnyView, floatingKey: Int) {
        let theme = theme
        if lastComposerKey != composerKey {
            lastComposerKey = composerKey
            composerHost.rootView = AnyView(
                composer
                    .environment(\.connTheme, theme)
                    .environment(\.composerResize) { [weak self] animation in self?.resizeComposer(animation) }
            )
        }
        if lastFloatingKey != floatingKey {
            lastFloatingKey = floatingKey
            floatingHost.rootView = AnyView(
                floating
                    .environment(\.connTheme, theme)
            )
        }
    }

    func update(rows newRows: [FeedRow], bottomPadding: CGFloat) {
        loadViewIfNeeded()
        applyingRows = true
        defer {
            applyingRows = false
            lastOffset = collectionView.contentOffset.y
        }
        let anchor = pinned ? nil : captureAnchor()
        rowsReadForTest += newRows.count
        var seen = Set<String>()
        let unique = newRows.filter { seen.insert($0.id).inserted }
        // Only rows whose content changed are redrawn; the others keep their cells as they are.
        let changed = Set(unique.filter { rows[$0.id]?.signature != $0.signature }.map(\.id))
        rows = Dictionary(unique.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let ids = unique.map(\.id)
        let items = unique.map { FeedLayout.Item(id: $0.id, gap: $0.gap) }
        let paddingChanged = layout.bottomPadding != bottomPadding
        layout.bottomPadding = bottomPadding

        let orderChanged = ids != order
        let oldFirst = order.first
        let oldLast = order.last
        // The cells' ids under the old order, before it changes.
        let live = liveIds().filter { changed.contains($0) || deferredLive.contains($0) }
        if orderChanged {
            measured = measured.filter { seen.contains($0.key) }
            staleOffscreen = staleOffscreen.filter { seen.contains($0) }
            deferredLive = deferredLive.filter { seen.contains($0) }
            if ids.first != oldFirst { requestedOlderEdge = nil }
            if ids.last != oldLast { requestedNewerEdge = nil }
        }
        order = ids
        let gapsChanged = layout.items != items
        layout.items = items

        // Fast path while scrolled up (`!pinned`) and the row list itself did not change:
        // 1. During active dragging/deceleration, defer all content-only updates (e.g. a streaming
        //    reply still partially visible as the reader flicks upward) until `settle()` so
        //    SwiftUI re-layout never stalls gesture frames.
        // 2. When idle and scrolled up, defer rows below the viewport, however near, without
        //    measuring, invalidating layout, or touching `contentOffset`.
        if !orderChanged && !pinned && !gapsChanged && !paddingChanged && !changed.isEmpty {
            let cv = collectionView
            if cv.isDragging || cv.isDecelerating {
                for id in changed { staleOffscreen.insert(id) }
                for id in live { deferredLive.insert(id) }
                updateChrome()
                return
            }
            let deferrable = live.isEmpty && changed.allSatisfy { id in
                guard measured[id] != nil, let index = order.firstIndex(of: id),
                      index < layout.frames.count else { return false }
                return isBelowView(layout.frames[index])
            }
            if deferrable {
                for id in changed {
                    staleOffscreen.insert(id)
                }
                updateChrome()
                return
            }
        }

        // A changed row already in a cell (a streaming reply) keeps its height for now; its cell
        // reports the new one when it redraws, so the row is laid out once per update, not twice.
        for id in live {
            staleOffscreen.remove(id)
            deferredLive.remove(id)
            if let row = rows[id], let entry = measured[id] { measured[id] = (row.signature, entry.height) }
        }
        // Old frame indices no longer describe the new order. Restore by id after the diff.
        if !orderChanged || pinned {
            measureNow(changed: changed)
        } else if let anchor {
            // Pre-measure the boundary rows immediately around the reader's anchor before applying
            // the prepended/evicted snapshot so scrolling across the page seam never hits 120 pt
            // estimate jumps.
            measureAround(anchor: anchor, changed: changed)
        }
        UIView.performWithoutAnimation {
            if orderChanged {
                var snapshot = NSDiffableDataSourceSnapshot<Int, String>()
                snapshot.appendSections([0])
                snapshot.appendItems(ids)
                snapshot.reconfigureItems(live)
                dataSource.apply(snapshot, animatingDifferences: false)
            } else {
                if gapsChanged || paddingChanged || !changed.isEmpty { layout.invalidateLayout() }
                if !live.isEmpty {
                    var snapshot = dataSource.snapshot()
                    snapshot.reconfigureItems(live)
                    dataSource.apply(snapshot, animatingDifferences: false)
                }
            }
            if let anchor {
                // Only mutate `contentOffset` when order changed or a row above/at the anchor may
                // have shifted; avoids fighting active drag/deceleration during bottom streaming.
                let cv = collectionView
                if orderChanged || (!cv.isDragging && !cv.isDecelerating) {
                    restore(anchor)
                }
                if let probe, orderChanged, let index = rowIndex(anchor), index < layout.frames.count {
                    let top = collectionView.contentOffset.y + collectionView.adjustedContentInset.top
                    probe.pageChanges += 1
                    probe.maxDrift = max(probe.maxDrift, abs(layout.frames[index].minY - top - anchor.offset))
                }
            } else {
                collectionView.setNeedsLayout()
            }
        }
        updateChrome()
        if orderChanged && !pinned {
            scheduleMeasuring()
        }
    }

    /// Longer text in one row, all else as it was. The other rows are neither read nor laid out:
    /// a row in view is redrawn and sized once, in its cell, and only what is under it moves.
    /// False when the feed is not laid out for that yet; the caller then updates every row.
    func update(row: FeedRow) -> Bool {
        let cv = collectionView
        // Streaming rows are at the end.
        guard isViewLoaded, let index = order.lastIndex(of: row.id), let current = rows[row.id],
              current.gap == row.gap, current.itemIds == row.itemIds,
              cv.bounds.width > 0, cv.bounds.width == measuredWidth, layout.isLaidOut else { return false }
        guard current.signature != row.signature else { return true }
        rows[row.id] = row
        let cell = cv.cellForItem(at: IndexPath(item: index, section: 0)) as? FeedCell
        let inView = cell != nil && cv.indexPathsForVisibleItems.contains { $0.item == index }
        if !pinned {
            // As for a full update: a gesture is never stalled by a redraw, and a row out of view
            // keeps its height until the reader comes to it.
            if cv.isDragging || cv.isDecelerating {
                staleOffscreen.insert(row.id)
                if inView { deferredLive.insert(row.id) }
                updateChrome()
                return true
            }
            if !inView {
                if measured[row.id] == nil { scheduleMeasuring() } else { staleOffscreen.insert(row.id) }
                updateChrome()
                return true
            }
        }
        applyingRows = true
        defer {
            applyingRows = false
            lastOffset = cv.contentOffset.y
        }
        staleOffscreen.remove(row.id)
        UIView.performWithoutAnimation {
            let height: CGFloat
            if let cell {
                configure(cell, id: row.id)
                height = cell.contentHeight(width: measuredWidth)
            } else {
                height = measure(row)
            }
            measured[row.id] = (row.signature, height)
            layout.resize(index, to: height)
            cv.setNeedsLayout()
        }
        updateChrome()
        return true
    }

    func perform(_ request: FeedScrollRequest?) {
        guard let request else {
            pendingScroll = nil
            return
        }
        guard request.id != lastRequest else { return }
        pendingScroll = request
        performPendingScroll()
    }

    private func performPendingScroll() {
        let cv = collectionView
        guard let request = pendingScroll, cv.bounds.width > 0, cv.bounds.height > 0,
              view.window != nil, hasContent else { return }
        if case let .item(position) = request.target, rowIndex(position) == nil { return }
        pendingScroll = nil
        lastRequest = request.id
        switch request.target {
        case .end:
            scrollToEnd()
        case let .item(position):
            pinned = false
            programmatic = true
            // A tall restored row may be much taller than its estimate.
            if let index = rowIndex(position), let row = rows[order[index]] {
                if measuredWidth != cv.bounds.width {
                    measured.removeAll()
                    measuredWidth = cv.bounds.width
                }
                measured[row.id] = (row.signature, measure(row))
                layout.invalidateLayout()
            }
            for _ in 0..<3 {
                restore(position)
                measureAhead()
            }
            programmatic = false
            scheduleMeasuring()
            updateChrome()
        }
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        performPendingScroll()
    }

    // MARK: - Measuring

    private func content(_ row: FeedRow) -> some View {
        row.content()
            .environment(\.connTheme, theme)
            .environment(\.feedExpansion, expansion)
            .environment(\.feedWidth, measuredWidth > 0 ? measuredWidth : nil)
            // The row's natural height for the width, whatever height the cell proposes: under an
            // exact height, text chose fewer lines (a list item truncated) and left the row short
            // of what the sizer measured.
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxHeight: .infinity, alignment: .top)
    }

    /// The row's height at the feed's width, laid out by SwiftUI as its cell will lay it out.
    private func measure(_ row: FeedRow) -> CGFloat {
        hiddenSizesForTest += 1
        sizer.rootView = AnyView(content(row))
        // The sizer is in the window: a row left in it is drawn, and animates, out of sight.
        defer { sizer.rootView = AnyView(EmptyView()) }
        let size = sizer.sizeThatFits(in: CGSize(width: measuredWidth, height: .greatestFiniteMagnitude))
        let scale = view.window?.screen.scale ?? 3
        return (size.height * scale).rounded(.up) / scale
    }

    private func needsMeasure(_ id: String) -> Bool {
        guard let row = rows[id] else { return false }
        return staleOffscreen.contains(id) || measured[id]?.signature != row.signature
    }

    /// Nothing in view depends on this row: it holds its last height until the reader needs it.
    private func keepsStaleHeight(_ id: String) -> Bool {
        !pinned && staleOffscreen.contains(id) && measured[id] != nil
    }

    private func isBelowView(_ frame: CGRect) -> Bool {
        frame.minY >= collectionView.contentOffset.y + collectionView.bounds.height
    }

    /// Measures, before the next layout, what the reader sees or is about to: changed rows in or
    /// near view, and the rows around the viewport (from the end when pinned). A measured row below
    /// the view waits until the reader comes to it; the rest follow in small batches (`measureMore`).
    private func measureNow(changed: Set<String>) {
        let width = collectionView.bounds.width
        guard width > 0 else { return }
        if width != measuredWidth {
            measuredWidth = width
            measured.removeAll()
            staleOffscreen.removeAll()
        }
        let cv = collectionView
        let screen = max(cv.bounds.height, 400)
        var wanted = Set<String>()
        if pinned || layout.frames.isEmpty {
            var covered: CGFloat = 0
            for id in order.reversed() {
                wanted.insert(id)
                covered += measured[id]?.height ?? FeedLayout.estimate
                if covered > screen * 2 { break }
            }
        } else {
            let top = cv.contentOffset.y - screen
            let bottom = cv.contentOffset.y + cv.bounds.height + screen
            for (index, id) in order.enumerated() where index < layout.frames.count {
                let frame = layout.frames[index]
                guard frame.maxY >= top && frame.minY <= bottom else { continue }
                if measured[id] == nil || !isBelowView(frame) { wanted.insert(id) }
            }
        }
        // Only synchronously re-measure changed rows that are near/in the viewport (or when pinned).
        // Off-screen changed rows (e.g. a streaming reply at the bottom while reading history) are
        // deferred via `staleOffscreen` so they never stall upward scrolling. One without a height
        // yet gets its first from `measureMore`.
        for id in changed {
            if wanted.contains(id) || pinned {
                wanted.insert(id)
            } else if measured[id] != nil {
                staleOffscreen.insert(id)
            }
        }
        for id in order where wanted.contains(id) && needsMeasure(id) {
            guard let row = rows[id] else { continue }
            staleOffscreen.remove(id)
            measured[id] = (row.signature, measure(row))
        }
        scheduleMeasuring()
    }

    /// Measures the anchored row and ~1.5 screens of newly prepended rows immediately above it
    /// (plus ~0.5 screen below) before applying an order-changing diff, so crossing a page seam
    /// upward never hits unmeasured 120 pt estimates.
    private func measureAround(anchor: FeedPosition, changed: Set<String>) {
        let width = collectionView.bounds.width
        guard width > 0 else { return }
        if width != measuredWidth {
            measuredWidth = width
            measured.removeAll()
        }
        guard let anchorIndex = rowIndex(anchor) else { return }
        let screen = max(collectionView.bounds.height, 400)
        var wanted = Set<String>()
        wanted.insert(order[anchorIndex])

        var coveredAbove: CGFloat = 0
        var idx = anchorIndex - 1
        while idx >= 0 && coveredAbove < screen * 1.5 {
            let id = order[idx]
            wanted.insert(id)
            if needsMeasure(id), let row = rows[id] {
                staleOffscreen.remove(id)
                let height = measure(row)
                measured[id] = (row.signature, height)
                coveredAbove += height
            } else {
                coveredAbove += measured[id]?.height ?? FeedLayout.estimate
            }
            idx -= 1
        }

        var coveredBelow: CGFloat = 0
        idx = anchorIndex
        while idx < order.count && coveredBelow < screen * 0.75 {
            let id = order[idx]
            wanted.insert(id)
            if needsMeasure(id), let row = rows[id] {
                staleOffscreen.remove(id)
                let height = measure(row)
                measured[id] = (row.signature, height)
                coveredBelow += height
            } else {
                coveredBelow += measured[id]?.height ?? FeedLayout.estimate
            }
            idx += 1
        }

        for id in changed where wanted.contains(id) && needsMeasure(id) {
            guard let row = rows[id] else { continue }
            staleOffscreen.remove(id)
            measured[id] = (row.signature, measure(row))
        }
    }

    private func scheduleMeasuring() {
        guard !measuringScheduled,
              order.contains(where: { needsMeasure($0) && !keepsStaleHeight($0) }) else { return }
        measuringScheduled = true
        DispatchQueue.main.async { [weak self] in
            self?.measuringScheduled = false
            self?.measureMore()
        }
    }

    /// A few more rows per run-loop turn, nearest the reader first. A row above the reader moves
    /// the offset by its change, so nothing in view shifts.
    private func measureMore() {
        guard measuredWidth > 0 else { return }
        let cv = collectionView
        // Pause off-screen batch measurement while the reader is actively dragging or decelerating
        // so `invalidateLayout` + `contentOffset` restoration never fights UIKit's gesture physics.
        // `measureAhead()` covers rows approaching the viewport, and `settle()` resumes this pass.
        guard !cv.isDragging && !cv.isDecelerating else { return }
        let center = cv.contentOffset.y + cv.bounds.height / 2
        let pending = order.enumerated().filter { needsMeasure($0.element) && !keepsStaleHeight($0.element) }
        guard !pending.isEmpty else { return }
        let nearest = pending.sorted { a, b in
            let fa = a.offset < layout.frames.count ? abs(layout.frames[a.offset].midY - center) : .greatestFiniteMagnitude
            let fb = b.offset < layout.frames.count ? abs(layout.frames[b.offset].midY - center) : .greatestFiniteMagnitude
            return fa < fb
        }.prefix(8)
        let deadline = CACurrentMediaTime() + 0.004
        var measuredAny = false
        for (_, id) in nearest {
            guard let row = rows[id] else { continue }
            staleOffscreen.remove(id)
            measured[id] = (row.signature, measure(row))
            measuredAny = true
            if CACurrentMediaTime() >= deadline { break }
        }
        if measuredAny {
            applyMeasurements()
            scheduleMeasuring()
        }
    }

    /// Expanding a row in view changes its height: measure the rows in view again, keeping the
    /// first one where it is on screen.
    private func remeasureLiveRows() {
        let anchor = pinned ? nil : captureAnchor()
        for id in liveIds() { measured[id] = nil }
        measureNow(changed: [])
        layout.invalidateLayout()
        if let anchor { restore(anchor) } else { collectionView.setNeedsLayout() }
    }

    override func traitCollectionDidChange(_ previous: UITraitCollection?) {
        super.traitCollectionDidChange(previous)
        if previous?.preferredContentSizeCategory != traitCollection.preferredContentSizeCategory {
            measured.removeAll()
            layout.invalidateLayout()
        }
    }

    // MARK: - Cells

    private func configure(_ cell: FeedCell, id: String) {
        deferredLive.remove(id)
        guard let row = rows[id] else {
            cell.show(AnyView(EmptyView()))
            cell.shown = nil
            return
        }
        cellsDrawnForTest += 1
        // Replaced text can equal the old one to SwiftUI, which then keeps the old in the views
        // under the row: a new identity makes them all from the exact text.
        if cell.shown?.id == id, ExactText.mayRespell(cell.texts, row.texts) { cell.spelling += 1 }
        cell.show(AnyView(content(row).id(FeedCell.Identity(id: id, spelling: cell.spelling))))
        cell.shown = (id, row.signature)
        cell.texts = row.texts
    }

    /// The collection view may prepare a cell before it is in view, and a row out of view is not
    /// redrawn as it changes: bring the cell up to date as it appears.
    func collectionView(_ collectionView: UICollectionView, willDisplay cell: UICollectionViewCell,
                        forItemAt indexPath: IndexPath) {
        guard let cell = cell as? FeedCell, let shown = cell.shown, let row = rows[shown.id],
              row.signature != shown.signature else { return }
        configure(cell, id: shown.id)
    }

    /// Flushes any visible cells whose content redraw was deferred during an active drag/flick.
    private func flushDeferredLive(keepAnchor: Bool) {
        guard !deferredLive.isEmpty else { return }
        let toRefresh = liveIds().filter { deferredLive.contains($0) }
        deferredLive.removeAll()
        guard !toRefresh.isEmpty else { return }
        let anchor = keepAnchor ? captureAnchor() : nil
        for id in toRefresh {
            staleOffscreen.remove(id)
            if let row = rows[id] {
                measured[id] = (row.signature, measure(row))
            }
        }
        applyingRows = true
        defer {
            applyingRows = false
            lastOffset = collectionView.contentOffset.y
        }
        UIView.performWithoutAnimation {
            layout.invalidateLayout()
            var snapshot = dataSource.snapshot()
            snapshot.reconfigureItems(toRefresh)
            dataSource.apply(snapshot, animatingDifferences: false)
            if let anchor { restore(anchor) }
        }
    }

    /// Rows whose cells exist now; only they need their content refreshed.
    private func liveIds() -> [String] {
        collectionView.indexPathsForVisibleItems.compactMap { $0.item < order.count ? order[$0.item] : nil }
    }

    // MARK: - Following the end

    private var followsEnd: Bool {
        let cv = collectionView
        return pinned && !programmatic && !cv.isTracking && !cv.isDragging && !cv.isDecelerating
    }

    private func clamp(_ y: CGFloat) -> CGFloat {
        min(max(y, -collectionView.adjustedContentInset.top), collectionView.maxOffsetY)
    }

    /// Prefer the actual cell. A split or merged fold can still contain the same item.
    private func rowIndex(_ position: FeedPosition) -> Int? {
        order.firstIndex(of: position.rowId) ?? order.firstIndex { rows[$0]?.itemIds.contains(position.itemId) == true }
    }

    private func captureAnchor() -> FeedPosition? {
        let cv = collectionView
        let top = cv.contentOffset.y + cv.adjustedContentInset.top
        guard let first = layout.firstIndex(endingBelow: top) else { return nil }
        for index in first..<layout.frames.count where index < order.count {
            let id = order[index]
            guard let item = rows[id]?.itemIds.first else { continue }
            return FeedPosition(rowId: id, itemId: item, offset: layout.frames[index].minY - top)
        }
        return nil
    }

    /// Puts the anchored row back where it was, so changes above it never move what is read.
    private func restore(_ anchor: FeedPosition) {
        let cv = collectionView
        cv.layoutIfNeeded()
        guard let index = rowIndex(anchor), index < layout.frames.count else { return }
        let target = clamp(layout.frames[index].minY - cv.adjustedContentInset.top - anchor.offset)
        if abs(target - cv.contentOffset.y) > 0.5 {
            cv.contentOffset.y = target
        }
    }

    /// Jump to the end at once, as desktop does. The rows near the end are measured first, so the
    /// end is where it will stay; an animated scroll aimed at guessed heights ran past it.
    private func scrollToEnd() {
        let cv = collectionView
        pinned = true
        scrollingUp = false
        programmatic = false
        view.layoutIfNeeded()
        flushDeferredLive(keepAnchor: false)
        measureNow(changed: [])
        layout.invalidateLayout()
        for _ in 0..<4 {
            cv.layoutIfNeeded()
            if abs(cv.contentOffset.y - cv.maxOffsetY) <= 0.5 { break }
            cv.setContentOffset(CGPoint(x: 0, y: cv.maxOffsetY), animated: false)
        }
        updateChrome()
    }

    private func settle() {
        let cv = collectionView
        let distance = cv.maxOffsetY - cv.contentOffset.y
        let atTop = cv.contentOffset.y <= -cv.adjustedContentInset.top + 1
        // Never re-pin to the end while scrolling upward, while an older page is in flight, or
        // after an upward pull at the top of a short tail that still has earlier history.
        let holdingForEarlier = scrollingUp || loadingEarlier
            || (hasEarlier && requestedOlderEdge != nil && atTop)
        // Within 24 pt of the end counts as the end only when settling downward (or already pinned).
        if !forceJump && !holdingForEarlier && distance <= 24 {
            pinned = true
            scrollingUp = false
            flushDeferredLive(keepAnchor: false)
            if distance > 0.5 { scrollToEnd() }
        } else {
            flushDeferredLive(keepAnchor: true)
        }
        reportPosition(settled: true)
        updateChrome()
        if !pinned {
            scheduleMeasuring()
            if scrollingUp || atTop {
                prefetch(newer: false)
            }
        }
    }

    private func reportPosition(settled: Bool) {
        if pinned && !forceJump {
            onPosition(nil, settled)
        } else if let position = captureAnchor() {
            onPosition(position, settled)
        }
    }

    private func updateChrome() {
        let cv = collectionView
        let distance = cv.maxOffsetY - cv.contentOffset.y
        // Shown once the reader is more than 100 pt above the end, hidden within it. Never while
        // pinned: rows growing at the end run ahead of the offset until the next pass follows.
        let shows = hasContent && (forceJump || (!pinned && distance > 100))
        if chrome.showsJump != shows {
            // Explicit, so the jump circle's entrance and exit play.
            withAnimation(.smooth(duration: 0.35)) { chrome.showsJump = shows }
            if shows { probe?.jumpShows += 1 }
        }
        probe?.report(cv, pinned: pinned, distance: distance, order: order, anchor: captureAnchor(),
                      newer: forceJump, measured: measured.count)
    }

    @objc private func dismissKeyboard() {
        view.window?.endEditing(true)
    }

    func gestureRecognizer(_ g: UIGestureRecognizer, shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer) -> Bool {
        true
    }

    /// The composer changed height on `animation`: lay its host and the feed inset out now, on the
    /// same animation. Left to the next pass, the host jumped to its new height while SwiftUI
    /// animated the content inside it.
    private func resizeComposer(_ animation: Animation) {
        UIView.animate(animation) {
            composerHost.view.invalidateIntrinsicContentSize()
            view.layoutIfNeeded()
        }
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        let cv = collectionView
        // Only the composer sets the inset: what floats above it never moves the feed.
        let bottom = max(0, view.bounds.maxY - composerHost.view.frame.minY)
        let inset = UIEdgeInsets(top: view.safeAreaInsets.top, left: 0, bottom: bottom, right: 0)
        if cv.contentInset != inset {
            layout.invalidateLayout()
            cv.contentInset = inset
            cv.verticalScrollIndicatorInsets = inset
            // Pinned: the inset change keeps the end in view (the keyboard, a growing composer).
            cv.setNeedsLayout()
            cv.layoutIfNeeded()
        }
    }

    // MARK: - UIScrollViewDelegate

    func scrollViewWillBeginDragging(_ scrollView: UIScrollView) {
        pinned = false
        programmatic = false
        requestedOlderEdge = nil
        requestedNewerEdge = nil
        lastOffset = scrollView.contentOffset.y
        reportPosition(settled: false)
    }

    func scrollViewDidScroll(_ scrollView: UIScrollView) {
        guard !applyingRows, !programmatic else { return }
        let movement = scrollView.contentOffset.y - lastOffset
        measureAhead()
        let y = scrollView.contentOffset.y
        defer { lastOffset = y }
        guard scrollView.isDragging || scrollView.isDecelerating else { return }
        let topLimit = -scrollView.adjustedContentInset.top
        let bottomLimit = collectionView.maxOffsetY
        let overscrolledTop = y < topLimit + 1 || lastOffset < topLimit + 1
        let overscrolledBottom = y > bottomLimit - 1 || lastOffset > bottomLimit - 1
        if movement < 0 && (scrollView.isDragging || !overscrolledBottom) {
            scrollingUp = true
        } else if movement > 0 && (scrollView.isDragging || !overscrolledTop) {
            scrollingUp = false
        }
        reportPosition(settled: false)
        if movement < 0 && (scrollView.isDragging || !overscrolledBottom) {
            prefetch(newer: false)
        } else if movement > 0 && (scrollView.isDragging || !overscrolledTop) {
            prefetch(newer: true)
        }
    }

    /// Rows within a screen and a half above or below the reader are measured before they come
    /// into view; the change of those above moves the offset atomically via invalidation context
    /// during active drags/deceleration so UIKit's gesture recognizer never snaps back.
    /// A row holding a stale height below the view is measured as it comes into view, and no
    /// sooner: a streaming one is stale again at the next flush, so measuring it on the way there
    /// would cost a hidden layout per flush.
    private func measureAhead() {
        let cv = collectionView
        let screen = cv.bounds.height
        let top = cv.contentOffset.y - screen * 1.5
        let bottom = cv.contentOffset.y + screen * 2.5
        let viewTop = cv.contentOffset.y + cv.adjustedContentInset.top
        var offsetDelta: CGFloat = 0
        var sizeDelta: CGFloat = 0
        var changed = false
        for index in (layout.firstIndex(endingBelow: top) ?? order.count)..<order.count {
            guard index < layout.frames.count, layout.frames[index].minY <= bottom else { break }
            let id = order[index]
            let frame = layout.frames[index]
            guard needsMeasure(id), let row = rows[id] else { continue }
            if keepsStaleHeight(id) && isBelowView(frame) { continue }
            let oldHeight = frame.height
            let newHeight = measure(row)
            staleOffscreen.remove(id)
            measured[id] = (row.signature, newHeight)
            let delta = newHeight - oldHeight
            sizeDelta += delta
            if frame.minY < viewTop - 0.5 {
                offsetDelta += delta
            }
            changed = true
        }
        if changed {
            if cv.isDragging || cv.isDecelerating {
                applyMeasurementsInScroll(offsetDelta: offsetDelta, sizeDelta: sizeDelta)
            } else {
                applyMeasurements()
            }
        }
    }

    /// Shifts `contentSize` and `contentOffset` through `UICollectionViewLayoutInvalidationContext`
    /// while the user is actively dragging or decelerating so UIKit updates the pan gesture
    /// baseline and deceleration target atomically without fighting the finger.
    private func applyMeasurementsInScroll(offsetDelta: CGFloat, sizeDelta: CGFloat) {
        let wasProgrammatic = programmatic
        programmatic = true
        let context = UICollectionViewLayoutInvalidationContext()
        if !followsEnd && abs(offsetDelta) > 0.5 {
            context.contentOffsetAdjustment = CGPoint(x: 0, y: offsetDelta)
        }
        if abs(sizeDelta) > 0.5 {
            context.contentSizeAdjustment = CGSize(width: 0, height: sizeDelta)
        }
        layout.invalidateLayout(with: context)
        collectionView.layoutIfNeeded()
        programmatic = wasProgrammatic
        lastOffset = collectionView.contentOffset.y
    }

    /// Layout can clamp the old offset when a page shrinks. Recompute from the visible row
    /// instead of adding a height delta to a potentially clamped value.
    private func applyMeasurements() {
        let anchor = followsEnd ? nil : captureAnchor()
        let wasProgrammatic = programmatic
        programmatic = true
        layout.invalidateLayout()
        if let anchor { restore(anchor) } else { collectionView.setNeedsLayout() }
        programmatic = wasProgrammatic
        lastOffset = collectionView.contentOffset.y
    }

    /// Ask once per edge while moving toward it. A dropped or failed call never locks the edge.
    private func prefetch(newer: Bool) {
        let cv = collectionView
        guard hasContent else { return }
        if newer {
            guard hasNewer, !loadingNewer, !loadingEarlier else { return }
            let distance = cv.maxOffsetY - cv.contentOffset.y
            guard distance < cv.bounds.height * 2.5,
                  let edge = order.last, edge != requestedNewerEdge else { return }
            if onPage(true) {
                requestedNewerEdge = edge
            }
        } else {
            guard hasEarlier, !loadingEarlier, !loadingNewer else { return }
            let distance = cv.contentOffset.y + cv.adjustedContentInset.top
            guard distance < cv.bounds.height * 2.5,
                  let edge = order.first, edge != requestedOlderEdge else { return }
            if onPage(false) {
                requestedOlderEdge = edge
            }
        }
    }

    func scrollViewDidEndDragging(_ scrollView: UIScrollView, willDecelerate decelerate: Bool) {
        if !decelerate { settle() }
    }

    func scrollViewDidEndDecelerating(_ scrollView: UIScrollView) {
        settle()
    }

    func scrollViewDidScrollToTop(_ scrollView: UIScrollView) {
        pinned = false
        scrollingUp = true
        reportPosition(settled: true)
        prefetch(newer: false)
    }

    func scrollViewShouldScrollToTop(_ scrollView: UIScrollView) -> Bool {
        pinned = false
        scrollingUp = true
        return true
    }

    // MARK: - Test inspection

    var isPinnedForTest: Bool { pinned }
    var measuredIdsForTest: Set<String> { Set(measured.keys) }
    var scrollViewForTest: FeedCollectionView { collectionView }

    func setScrollingUpForTest(_ value: Bool) { scrollingUp = value }
    func triggerSettleForTest() { settle() }
    func triggerPrefetchForTest(newer: Bool) { prefetch(newer: newer) }
    func rowFrameForTest(_ id: String) -> CGRect? {
        guard let index = order.firstIndex(of: id), index < layout.frames.count else { return nil }
        return layout.frames[index]
    }
}

/// The feed's scroll view: after each layout pass it keeps the end in view while pinned, and
/// reports the pass so the jump button follows the distance to the end.
final class FeedCollectionView: UICollectionView {
    var followsEnd: () -> Bool = { false }
    var didLayout: () -> Void = {}

    var maxOffsetY: CGFloat {
        max(-adjustedContentInset.top, contentSize.height + adjustedContentInset.bottom - bounds.height)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        // Rows measured on the way in change the content height; a few passes settle it.
        var passes = 0
        while followsEnd(), abs(contentOffset.y - maxOffsetY) > 0.5, passes < 4 {
            contentOffset.y = maxOffsetY
            super.layoutSubviews()
            passes += 1
        }
        didLayout()
    }
}

/// A plain stack of full-width rows. Heights are measured by the cells and kept by row id; when a
/// row above the reader changes height, the offset moves with it, so what is read stays put.
final class FeedLayout: UICollectionViewLayout {
    struct Item: Equatable {
        let id: String
        let gap: CGFloat
    }

    var items: [Item] = [] {
        didSet { framesDirty = true }
    }
    let topPadding: CGFloat = 12
    var bottomPadding: CGFloat = 38
    var followsEnd: () -> Bool = { false }
    /// The controller's measured height for a row, nil until it has one.
    var height: (String) -> CGFloat? = { _ in nil }
    /// A cell reported a different height (its own state changed, such as a card expanding).
    var selfSized: (String, CGFloat) -> Void = { _, _ in }
    private(set) var frames: [CGRect] = []
    /// Every frame is worked out again at the next `prepare`: set by any change but `resize`'s own,
    /// which has already moved the frames it touches.
    private var framesDirty = true
    /// The rows sit lower than the top, as they do not fill the view.
    private var bottomAligned = false
    /// The height rows show in, between the bars, when the frames were worked out.
    private var visibleHeight: CGFloat = 0
    /// Row frames worked out since the feed began, for tests.
    private(set) var framesBuilt = 0
    private var width: CGFloat = 0
    private var contentHeight: CGFloat = 0
    static let estimate: CGFloat = 120

    /// One frame per row, for the rows and width as they are.
    var isLaidOut: Bool {
        guard let cv = collectionView else { return false }
        return !frames.isEmpty && frames.count == items.count && width == cv.bounds.width
    }

    /// Row `index` has a new height: moves only the rows under it.
    func resize(_ index: Int, to height: CGFloat) {
        guard index < frames.count else { return }
        let delta = height - frames[index].height
        guard abs(delta) > 0.01 else { return }
        // Rows that do not fill the view hang from its end: all of the few there are move.
        guard !bottomAligned, contentHeight + delta >= visibleHeight else { return invalidateLayout() }
        frames[index].size.height = height
        for below in frames.indices[(index + 1)...] { frames[below].origin.y += delta }
        framesBuilt += frames.count - index
        contentHeight += delta
        let context = UICollectionViewLayoutInvalidationContext()
        context.contentSizeAdjustment = CGSize(width: 0, height: delta)
        context.invalidateItems(at: (index..<frames.count).map { IndexPath(item: $0, section: 0) })
        let wasDirty = framesDirty
        invalidateLayout(with: context)
        framesDirty = wasDirty
    }

    override func invalidateLayout() {
        framesDirty = true
        super.invalidateLayout()
    }

    override func invalidateLayout(with context: UICollectionViewLayoutInvalidationContext) {
        framesDirty = true
        super.invalidateLayout(with: context)
    }

    override func prepare() {
        super.prepare()
        guard let cv = collectionView else { return }
        let count = cv.numberOfSections > 0 ? cv.numberOfItems(inSection: 0) : 0
        let visible = cv.bounds.height - cv.adjustedContentInset.top - cv.adjustedContentInset.bottom
        if !framesDirty, width == cv.bounds.width, visibleHeight == visible, frames.count == count { return }
        framesDirty = false
        visibleHeight = visible
        width = cv.bounds.width
        framesBuilt += count
        frames.removeAll(keepingCapacity: true)
        var y = topPadding
        for (index, item) in items.prefix(count).enumerated() {
            if index > 0 { y += item.gap }
            let height = height(item.id) ?? Self.estimate
            frames.append(CGRect(x: 0, y: y, width: width, height: height))
            y += height
        }
        contentHeight = frames.isEmpty ? 0 : y + bottomPadding
        // A thread shorter than the screen sits at the bottom, against the composer, so the end
        // stays where it is as messages arrive and the thread grows upward.
        bottomAligned = !frames.isEmpty && contentHeight < visible
        if bottomAligned {
            let shift = visible - contentHeight
            frames = frames.map { $0.offsetBy(dx: 0, dy: shift) }
            contentHeight = visible
        }
    }

    override var collectionViewContentSize: CGSize {
        CGSize(width: width, height: contentHeight)
    }

    /// The first row whose bottom is below `y`.
    func firstIndex(endingBelow y: CGFloat) -> Int? {
        var low = 0
        var high = frames.count
        while low < high {
            let mid = (low + high) / 2
            if frames[mid].maxY <= y { low = mid + 1 } else { high = mid }
        }
        return low < frames.count ? low : nil
    }

    override func layoutAttributesForElements(in rect: CGRect) -> [UICollectionViewLayoutAttributes]? {
        guard var index = firstIndex(endingBelow: rect.minY) else { return [] }
        var result: [UICollectionViewLayoutAttributes] = []
        while index < frames.count, frames[index].minY <= rect.maxY {
            result.append(attributes(index))
            index += 1
        }
        return result
    }

    override func layoutAttributesForItem(at indexPath: IndexPath) -> UICollectionViewLayoutAttributes? {
        indexPath.item < frames.count ? attributes(indexPath.item) : nil
    }

    private func attributes(_ index: Int) -> UICollectionViewLayoutAttributes {
        let attributes = UICollectionViewLayoutAttributes(forCellWith: IndexPath(item: index, section: 0))
        attributes.frame = frames[index]
        return attributes
    }

    override func shouldInvalidateLayout(forBoundsChange newBounds: CGRect) -> Bool {
        newBounds.width != width
    }

    override func shouldInvalidateLayout(
        forPreferredLayoutAttributes preferred: UICollectionViewLayoutAttributes,
        withOriginalAttributes original: UICollectionViewLayoutAttributes
    ) -> Bool {
        // Rows arrive measured; only a real change inside a cell (more than a point) counts.
        abs(preferred.size.height - original.size.height) > 1
    }

    override func invalidationContext(
        forPreferredLayoutAttributes preferred: UICollectionViewLayoutAttributes,
        withOriginalAttributes original: UICollectionViewLayoutAttributes
    ) -> UICollectionViewLayoutInvalidationContext {
        let context = super.invalidationContext(forPreferredLayoutAttributes: preferred, withOriginalAttributes: original)
        let index = original.indexPath.item
        guard index < items.count, index < frames.count, let cv = collectionView else { return context }
        let id = items[index].id
        let old = frames[index]
        let delta = preferred.size.height - old.height
        selfSized(id, preferred.size.height)
        let top = cv.contentOffset.y + cv.adjustedContentInset.top
        // A row wholly or partially above the reader's top edge grows upward off-screen instead of
        // shoving visible rows downward; growth in view or below stays put while unpinned.
        if !followsEnd() && old.minY < top - 0.5 {
            context.contentOffsetAdjustment = CGPoint(x: 0, y: delta)
        }
        context.contentSizeAdjustment = CGSize(width: 0, height: delta)
        return context
    }
}

/// Hosts one SwiftUI row. A hosting controller with no safe-area regions, like the composer's:
/// `UIHostingConfiguration` padded rows for the navigation bar and composer areas they scrolled
/// under, so they grew and shrank as they moved. The off-screen sizer uses the same setup.
final class FeedCell: UICollectionViewCell {
    private let host = UIHostingController(rootView: AnyView(EmptyView()))
    /// The row this cell draws, and the signature it was drawn from.
    var shown: (id: String, signature: Int)?
    var texts: [String] = []
    /// Grows when the row's text is replaced, and is part of its SwiftUI identity.
    var spelling = 0

    struct Identity: Hashable {
        let id: String
        let spelling: Int
    }

    override init(frame: CGRect) {
        super.init(frame: frame)
        host.safeAreaRegions = []
        host.view.backgroundColor = .clear
        host.view.translatesAutoresizingMaskIntoConstraints = false
        contentView.addSubview(host.view)
        NSLayoutConstraint.activate([
            host.view.topAnchor.constraint(equalTo: contentView.topAnchor),
            host.view.bottomAnchor.constraint(equalTo: contentView.bottomAnchor),
            host.view.leadingAnchor.constraint(equalTo: contentView.leadingAnchor),
            host.view.trailingAnchor.constraint(equalTo: contentView.trailingAnchor),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func show(_ content: AnyView) {
        host.rootView = content
    }

    /// The row's own size at the cell's width; differs from the layout only when the row's state
    /// changed inside the cell.
    override func preferredLayoutAttributesFitting(
        _ layoutAttributes: UICollectionViewLayoutAttributes
    ) -> UICollectionViewLayoutAttributes {
        let attributes = layoutAttributes.copy() as! UICollectionViewLayoutAttributes
        let width = layoutAttributes.size.width
        attributes.size = CGSize(width: width, height: contentHeight(width: width))
        return attributes
    }

    func contentHeight(width: CGFloat) -> CGFloat {
        let size = host.sizeThatFits(in: CGSize(width: width, height: .greatestFiniteMagnitude))
        let scale = traitCollection.displayScale > 0 ? traitCollection.displayScale : 3
        return (size.height * scale).rounded(.up) / scale
    }
}

/// Passes touches through except over the floating buttons, so the feed under the empty part of
/// the row still scrolls and takes taps.
final class PassthroughView: UIView {
    var interactiveFrame: CGRect = .zero

    override func hitTest(_ point: CGPoint, with event: UIEvent?) -> UIView? {
        guard interactiveFrame.insetBy(dx: -4, dy: -4).contains(point) else { return nil }
        return super.hitTest(point, with: event)
    }
}

/// UI tests only (`CONN_FEED_PROBE`): the feed's scroll state as an accessibility value, and
/// how many frames were drawn and how many were late (hitches) since launch.
final class FeedProbeView: UIView {
    private var link: CADisplayLink?
    private var frames = 0
    private var hitches = 0
    private var last: CFTimeInterval = 0
    private var first: CFTimeInterval = 0
    /// The longest frame gap (a main-thread hang) in ms, and when the last gap over 100 ms
    /// ended, in ms since the feed came on screen.
    private var maxGap = 0
    private var lastHangEnd = 0
    private var state = ""
    /// How many times the jump circle came in since launch.
    var jumpShows = 0
    var pageChanges = 0
    var maxDrift: CGFloat = 0

    override init(frame: CGRect) {
        super.init(frame: frame)
        isAccessibilityElement = true
        accessibilityIdentifier = "thread.feedProbe"
        accessibilityLabel = "feed probe"
        isUserInteractionEnabled = false
        backgroundColor = UIColor.black.withAlphaComponent(0.01)
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        link?.invalidate()
        link = nil
        guard window != nil else { return }
        let link = CADisplayLink(target: ProbeTicker(self), selector: #selector(ProbeTicker.tick(_:)))
        link.preferredFrameRateRange = CAFrameRateRange(minimum: 60, maximum: 120, preferred: 120)
        link.add(to: .main, forMode: .common)
        self.link = link
    }

    fileprivate func tick(_ link: CADisplayLink) {
        if last > 0 {
            frames += 1
            // Late by more than half a frame: a hitch.
            if link.timestamp - last > (link.targetTimestamp - link.timestamp) * 1.5 { hitches += 1 }
            let gap = Int((link.timestamp - last) * 1000)
            maxGap = max(maxGap, gap)
            if gap > 100 { lastHangEnd = Int((link.timestamp - first) * 1000) }
        } else {
            first = link.timestamp
        }
        last = link.timestamp
        publish()
    }

    private func publish() {
        let value = state + " fr=\(frames) hitch=\(hitches) gap=\(maxGap) hang=\(lastHangEnd) js=\(jumpShows)"
        if accessibilityValue != value { accessibilityValue = value }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func report(_ cv: UICollectionView, pinned: Bool, distance: CGFloat, order: [String], anchor: FeedPosition?, newer: Bool, measured: Int) {
        let value = String(format: "y=%.1f max=%.1f dist=%.1f h=%.1f vh=%.1f it=%.1f ib=%.1f pin=%d drag=%d dec=%d n=%d",
                           cv.contentOffset.y, cv.contentOffset.y + distance, distance, cv.contentSize.height,
                           cv.bounds.height, cv.adjustedContentInset.top, cv.adjustedContentInset.bottom,
                           pinned ? 1 : 0, cv.isDragging ? 1 : 0, cv.isDecelerating ? 1 : 0, order.count)
        state = value + " anchor=\(anchor?.itemId ?? "-") off=\(Int((anchor?.offset ?? 0).rounded()))"
            + " newer=\(newer ? 1 : 0) measured=\(measured) changes=\(pageChanges) drift=\(Int(maxDrift.rounded(.up)))"
        publish()
    }
}

@MainActor
private final class ProbeTicker: NSObject {
    weak var probe: FeedProbeView?
    init(_ probe: FeedProbeView) { self.probe = probe }
    @objc func tick(_ link: CADisplayLink) { probe?.tick(link) }
}
