import ApplicationServices
import AVFoundation
import Cocoa
import Carbon
import Sparkle

enum AgentState: String {
    case attention
    case working
    case idle
}

/// A Bash command an agent started that is still running (a background
/// task, or the current tool call).
struct AgentTask {
    let pid: Int
    let command: String
}

struct AgentInstance {
    let pid: Int
    let kind: String
    let project: String
    let branch: String
    let cwd: String
    let state: AgentState
    let ageSecs: Int?
    var attentionReason: String? = nil
    /// Auto-resume status after a network drop cut the agent's turn off.
    var resumeNote: String? = nil
    var tasks: [AgentTask] = []
    /// Claude Code: the session's name (/rename) and its profile.
    var name: String? = nil
    var profile: String? = nil
}

/// A Claude Code profile (CLAUDE_CONFIG_DIR) and the account it uses.
struct ProfileInfo {
    let name: String
    let dir: String
    let account: String?
    let sessions: Int
}

struct AgentGroup {
    let kind: String
    let project: String
    let branch: String
    let state: AgentState
    let instances: [AgentInstance]

    /// Named sessions get a row each, so all instances share it.
    var name: String? {
        instances[0].name
    }

    var profile: String? {
        instances[0].profile
    }

    /// The project, then the session's name when it says something more.
    var title: String {
        guard let name, !name.isEmpty, name.lowercased() != project.lowercased() else {
            return project
        }
        return "\(project) · \(name)"
    }

    var primaryPid: Int {
        instances[0].pid
    }

    var ageSecs: Int? {
        instances.compactMap(\.ageSecs).max()
    }

    var attentionReason: String? {
        instances.lazy.compactMap(\.attentionReason).first
    }

    var resumeNote: String? {
        instances.lazy.compactMap(\.resumeNote).first
    }

    var tasks: [AgentTask] {
        instances.flatMap(\.tasks)
    }
}

/// Manual override of the sleep behavior (mirrors the CLI's `asp force`).
enum SleepOverride: String {
    case auto
    case awake
    case sleep
    case whenDone = "when-done"
}

struct InstanceList {
    let agents: [AgentInstance]
    let activeCount: Int
    let hooksInstalled: Bool
    let sleepDisabled: Bool
    let manualEnabled: Bool
    let force: SleepOverride
    let thermalWarning: Bool
    /// "Sleep when done" time limit: sleep by then even if agents still work.
    var sleepBy: Date? = nil
    /// Type "continue" into agents a network drop cut off.
    var autoResume: Bool = true
    /// Nightly sleep time ("HH:MM"), nil when off.
    var bedtime: String? = nil
    /// Sleep on battery at or below this charge (%), nil when off.
    var lowBatterySleep: Int? = 10
    /// On battery at or below that charge right now: agents no longer keep
    /// the Mac awake.
    var lowBattery: Bool = false
    /// Claude Code profiles and their accounts.
    var profiles: [ProfileInfo] = []
    /// Shown in the menu bar; nil when the list couldn't be read.
    var menuIcon: Bool? = nil

    static let empty = InstanceList(
        agents: [], activeCount: 0, hooksInstalled: true, sleepDisabled: false,
        manualEnabled: true, force: .auto, thermalWarning: false)

    func withForce(_ value: SleepOverride, sleepBy: Date? = nil) -> InstanceList {
        InstanceList(
            agents: agents, activeCount: activeCount, hooksInstalled: hooksInstalled,
            sleepDisabled: sleepDisabled, manualEnabled: manualEnabled,
            force: value, thermalWarning: thermalWarning, sleepBy: sleepBy,
            autoResume: autoResume, bedtime: bedtime, lowBatterySleep: lowBatterySleep,
            lowBattery: lowBattery, profiles: profiles, menuIcon: menuIcon)
    }

    func agents(in state: AgentState) -> [AgentInstance] {
        agents.filter { $0.state == state }
    }

    func groups(in state: AgentState) -> [AgentGroup] {
        var order: [String] = []
        var grouped: [String: [AgentInstance]] = [:]

        for agent in agents(in: state).sorted(by: {
            let left = ($0.project.lowercased(), $0.kind.lowercased(), ($0.name ?? "").lowercased(), $0.pid)
            let right = ($1.project.lowercased(), $1.kind.lowercased(), ($1.name ?? "").lowercased(), $1.pid)
            return left < right
        }) {
            // A named session is told apart from the project's others.
            let key = "\(agent.kind)\u{1f}\(agent.project)\u{1f}\(agent.branch)\u{1f}\(agent.name ?? "")\u{1f}\(agent.name == nil ? "" : String(agent.pid))"
            if grouped[key] == nil {
                order.append(key)
            }
            grouped[key, default: []].append(agent)
        }

        return order.compactMap { key in
            guard let instances = grouped[key], let first = instances.first else {
                return nil
            }
            return AgentGroup(
                kind: first.kind,
                project: first.project,
                branch: first.branch,
                state: state,
                instances: instances
            )
        }
    }
}

private final class FlippedView: NSView {
    override var isFlipped: Bool { true }
}

private final class ActionButton: NSButton {
    var onPress: (() -> Void)?

    convenience init(title: String, onPress: @escaping () -> Void) {
        self.init(frame: .zero)
        self.title = title
        self.onPress = onPress
        target = self
        action = #selector(press)
    }

    @objc private func press() {
        onPress?()
    }
}

private final class AgentRowView: NSControl {
    var onClick: (() -> Void)?
    private var trackingAreaRef: NSTrackingArea?

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.cornerRadius = 9
        layer?.backgroundColor = NSColor.labelColor.withAlphaComponent(0.045).cgColor
        setAccessibilityRole(.button)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override var acceptsFirstResponder: Bool { true }

    /// The whole row is one click target, except its own buttons (Stop).
    override func hitTest(_ point: NSPoint) -> NSView? {
        guard let hit = super.hitTest(point) else { return nil }
        return hit is NSButton ? hit : self
    }

    override func mouseDown(with event: NSEvent) {
        layer?.backgroundColor = NSColor.selectedControlColor
            .withAlphaComponent(0.16).cgColor
    }

    override func mouseUp(with event: NSEvent) {
        updateBackground(hovered: bounds.contains(convert(event.locationInWindow, from: nil)))
        if bounds.contains(convert(event.locationInWindow, from: nil)) {
            activate()
        }
    }

    override func keyDown(with event: NSEvent) {
        if event.keyCode == 36 || event.keyCode == 49 {
            activate()
        } else {
            super.keyDown(with: event)
        }
    }

    override func accessibilityPerformPress() -> Bool {
        activate()
        return true
    }

    override func updateTrackingAreas() {
        if let trackingAreaRef {
            removeTrackingArea(trackingAreaRef)
        }
        let area = NSTrackingArea(
            rect: bounds,
            options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        trackingAreaRef = area
        super.updateTrackingAreas()
    }

    override func mouseEntered(with event: NSEvent) {
        updateBackground(hovered: true)
    }

    override func mouseExited(with event: NSEvent) {
        updateBackground(hovered: false)
    }

    private func updateBackground(hovered: Bool) {
        layer?.backgroundColor = hovered
            ? NSColor.selectedControlColor.withAlphaComponent(0.10).cgColor
            : NSColor.labelColor.withAlphaComponent(0.045).cgColor
    }

    private func activate() {
        onClick?()
    }
}

private final class AgentPopoverViewController: NSViewController {
    var onFocus: ((Int) -> Void)?
    var onStopTasks: (([Int]) -> Void)?
    var onSettings: (() -> Void)?
    var onInstallHooks: (() -> Void)?
    var onMore: ((NSButton) -> Void)?
    var onSleepOverride: ((SleepOverride) -> Void)?
    /// "Sleep when done" time limit in minutes from now; nil = no limit.
    var onSleepLimit: ((Int?) -> Void)?
    /// "Custom…": the user types any duration (17h, 1h30, 45m).
    var onSleepLimitCustom: (() -> Void)?
    var onInstallUpdate: (() -> Void)?

    private var currentList = InstanceList.empty
    private var showAllIdle = false
    /// Several Claude Code profiles: each row says which one it runs under.
    private var showsProfiles = false
    private var updateAvailable = false

    func setUpdateAvailable(_ available: Bool) {
        updateAvailable = available
    }

    override func loadView() {
        let effect = NSVisualEffectView()
        effect.material = .popover
        effect.blendingMode = .behindWindow
        effect.state = .active
        view = effect
        render(.empty)
    }

    func render(_ list: InstanceList) {
        currentList = list
        guard isViewLoaded else { return }

        view.subviews.forEach { $0.removeFromSuperview() }

        let root = NSStackView()
        root.orientation = .vertical
        root.alignment = .leading
        root.spacing = 0
        root.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(root)

        let header = makeHeader(for: list)
        root.addArrangedSubview(header)
        header.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true

        let topRule = separator()
        root.addArrangedSubview(topRule)
        topRule.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true

        let scrollView = makeAgentList(for: list)
        root.addArrangedSubview(scrollView)
        scrollView.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true

        let bottomRule = separator()
        root.addArrangedSubview(bottomRule)
        bottomRule.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true

        let forceAwakeRow = makeSleepOverrideRow(for: list)
        root.addArrangedSubview(forceAwakeRow)
        forceAwakeRow.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true

        let footerRule = separator()
        root.addArrangedSubview(footerRule)
        footerRule.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true

        let footer = makeFooter(for: list)
        root.addArrangedSubview(footer)
        footer.widthAnchor.constraint(equalTo: root.widthAnchor).isActive = true

        // The header's third line: the Claude account in use.
        let accountLine = accountText(for: list.profiles) == nil ? 0 : 16
        NSLayoutConstraint.activate([
            root.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            root.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            root.topAnchor.constraint(equalTo: view.topAnchor),
            root.bottomAnchor.constraint(equalTo: view.bottomAnchor),
            header.heightAnchor.constraint(equalToConstant: 76 + CGFloat(accountLine)),
            forceAwakeRow.heightAnchor.constraint(equalToConstant: list.force == .whenDone ? 76 : 46),
            footer.heightAnchor.constraint(equalToConstant: 50),
            scrollView.heightAnchor.constraint(greaterThanOrEqualToConstant: 120),
        ])

        let visibleGroups = list.groups(in: .attention)
            + list.groups(in: .working)
            + list.groups(in: .idle).prefix(showAllIdle ? 8 : 3)
        let rowsHeight = visibleGroups.reduce(0) { $0 + 54 + detailLines(for: $1).count * 15 }
        let limitLine = list.force == .whenDone ? 30 : 0
        let accountsHeight = showsAccountsSection(list) ? 34 + list.profiles.count * 20 : 0
        let height = min(716, max(376, 226 + accountLine + limitLine + rowsHeight + accountsHeight))
        // The 4-segment control's width follows the system's font metrics;
        // with a fixed 390pt it overflowed and the popover clipped its right
        // edge (issue #10). Widen to whatever the control and its margins need.
        let width = min(520, max(390, ceil(forceAwakeRow.fittingSize.width)))
        preferredContentSize = NSSize(width: width, height: CGFloat(height))
    }

    private func makeHeader(for list: InstanceList) -> NSView {
        let container = NSView()
        let title = label("Agents", size: 17, weight: .semibold, color: .labelColor)
        let summary = label(summaryText(for: list), size: 12, color: .secondaryLabelColor)
        let textStack = NSStackView(views: [title, summary])
        textStack.orientation = .vertical
        textStack.alignment = .leading
        textStack.spacing = 3
        textStack.translatesAutoresizingMaskIntoConstraints = false

        let status = statusPill(for: list)
        status.translatesAutoresizingMaskIntoConstraints = false

        container.addSubview(textStack)
        container.addSubview(status)
        var constraints = [
            textStack.leadingAnchor.constraint(equalTo: container.leadingAnchor, constant: 18),
            status.leadingAnchor.constraint(greaterThanOrEqualTo: textStack.trailingAnchor, constant: 12),
            status.trailingAnchor.constraint(equalTo: container.trailingAnchor, constant: -18),
            status.centerYAnchor.constraint(equalTo: textStack.centerYAnchor),
        ]
        if let account = accountText(for: list.profiles) {
            // Below the pill, so it can use the header's whole width.
            let field = label(account.text, size: 11, color: .tertiaryLabelColor)
            field.lineBreakMode = .byTruncatingMiddle
            field.toolTip = account.toolTip
            field.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            field.translatesAutoresizingMaskIntoConstraints = false
            container.addSubview(field)
            constraints += [
                textStack.topAnchor.constraint(equalTo: container.topAnchor, constant: 14),
                field.topAnchor.constraint(equalTo: textStack.bottomAnchor, constant: 3),
                field.leadingAnchor.constraint(equalTo: textStack.leadingAnchor),
                field.trailingAnchor.constraint(lessThanOrEqualTo: container.trailingAnchor, constant: -18),
            ]
        } else {
            constraints.append(textStack.centerYAnchor.constraint(equalTo: container.centerYAnchor))
        }
        NSLayoutConstraint.activate(constraints)
        return container
    }

    /// The Claude account in use, under the summary: the one every profile
    /// shares, or how many there are (each profile's is listed below).
    private func accountText(for profiles: [ProfileInfo]) -> (text: String, toolTip: String)? {
        let accounts = Set(profiles.compactMap(\.account))
        guard !accounts.isEmpty else { return nil }
        let detail = profiles
            .map { "\($0.name) (\($0.dir)): \($0.account ?? "no account")" }
            .joined(separator: "\n")
        if accounts.count == 1, let account = accounts.first {
            let scope = profiles.count > 1 ? "  ·  all \(profiles.count) profiles" : ""
            return ("Claude: \(account)\(scope)", detail)
        }
        return ("\(accounts.count) Claude accounts  ·  \(profiles.count) profiles", detail)
    }

    private func makeAgentList(for list: InstanceList) -> NSScrollView {
        let scrollView = NSScrollView()
        scrollView.drawsBackground = false
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.scrollerStyle = .overlay

        let document = FlippedView()
        document.translatesAutoresizingMaskIntoConstraints = false
        let stack = NSStackView()
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 14
        stack.edgeInsets = NSEdgeInsets(top: 14, left: 16, bottom: 14, right: 16)
        stack.translatesAutoresizingMaskIntoConstraints = false
        document.addSubview(stack)
        scrollView.documentView = document

        NSLayoutConstraint.activate([
            document.widthAnchor.constraint(equalTo: scrollView.contentView.widthAnchor),
            stack.leadingAnchor.constraint(equalTo: document.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: document.trailingAnchor),
            stack.topAnchor.constraint(equalTo: document.topAnchor),
            stack.bottomAnchor.constraint(equalTo: document.bottomAnchor),
        ])

        showsProfiles = list.profiles.count > 1
        let attention = list.groups(in: .attention)
        let working = list.groups(in: .working)
        let idle = list.groups(in: .idle)

        if !attention.isEmpty {
            let section = makeSection(
                title: "NEEDS YOU",
                count: list.agents(in: .attention).count,
                color: .systemOrange,
                groups: attention
            )
            stack.addArrangedSubview(section)
            section.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -32).isActive = true
        }

        if !working.isEmpty {
            let section = makeSection(
                title: "WORKING",
                count: list.agents(in: .working).count,
                color: .systemGreen,
                groups: working
            )
            stack.addArrangedSubview(section)
            section.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -32).isActive = true
        }

        if attention.isEmpty && working.isEmpty && idle.isEmpty {
            let empty = makeEmptyState()
            stack.addArrangedSubview(empty)
            empty.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -32).isActive = true
        } else if !idle.isEmpty {
            let visibleIdle = showAllIdle ? idle : Array(idle.prefix(3))
            let section = makeSection(
                title: "IDLE",
                count: list.agents(in: .idle).count,
                color: .tertiaryLabelColor,
                groups: visibleIdle
            )
            stack.addArrangedSubview(section)
            section.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -32).isActive = true

            if idle.count > 3 {
                let hiddenCount = idle.count - 3
                let title = showAllIdle ? "Show less" : "Show \(hiddenCount) more idle"
                let showMore = NSButton(title: title, target: self, action: #selector(toggleIdle))
                showMore.isBordered = false
                showMore.font = NSFont.systemFont(ofSize: 11, weight: .medium)
                showMore.setAccessibilityLabel(title)
                stack.addArrangedSubview(showMore)
            }
        }

        if showsAccountsSection(list) {
            let accounts = makeAccountsSection(list.profiles)
            stack.addArrangedSubview(accounts)
            accounts.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -32).isActive = true
        }

        return scrollView
    }

    private func showsAccountsSection(_ list: InstanceList) -> Bool {
        Set(list.profiles.map { $0.account ?? "" }).count > 1
    }

    /// Which Claude account each profile uses, when they don't all share one.
    private func makeAccountsSection(_ profiles: [ProfileInfo]) -> NSView {
        let section = NSStackView()
        section.orientation = .vertical
        section.alignment = .leading
        section.spacing = 4
        section.addArrangedSubview(
            label("CLAUDE ACCOUNTS", size: 10, weight: .semibold, color: .tertiaryLabelColor))

        func sessions(_ count: Int) -> String {
            count == 0 ? "no session" : count == 1 ? "1 session" : "\(count) sessions"
        }
        let lines = profiles.map { profile in
            (
                text: "\(profile.name)  ·  \(profile.account ?? "not logged in with an account")  ·  \(sessions(profile.sessions))",
                toolTip: profile.dir
            )
        }
        for line in lines {
            let field = label(line.text, size: 11, color: .secondaryLabelColor)
            field.lineBreakMode = .byTruncatingMiddle
            field.toolTip = line.toolTip
            field.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            section.addArrangedSubview(field)
        }
        return section
    }

    private func makeSection(
        title: String,
        count: Int,
        color: NSColor,
        groups: [AgentGroup]
    ) -> NSView {
        let section = NSStackView()
        section.orientation = .vertical
        section.alignment = .leading
        section.spacing = 6

        let heading = label("\(title)  \(count)", size: 10, weight: .semibold, color: color)
        section.addArrangedSubview(heading)

        for group in groups {
            let row = makeAgentRow(group)
            section.addArrangedSubview(row)
            row.widthAnchor.constraint(equalTo: section.widthAnchor).isActive = true
        }
        return section
    }

    private func makeAgentRow(_ group: AgentGroup) -> AgentRowView {
        let row = AgentRowView()
        row.toolTip = group.instances.first?.cwd
        row.setAccessibilityLabel("\(group.title), \(group.kind), \(statusText(for: group))")
        row.onClick = { [weak self] in self?.onFocus?(group.primaryPid) }

        let color = stateColor(group.state)
        let badge = NSView()
        badge.wantsLayer = true
        badge.layer?.cornerRadius = 12
        badge.layer?.backgroundColor = color.withAlphaComponent(0.14).cgColor
        badge.translatesAutoresizingMaskIntoConstraints = false
        let initials = label(agentInitials(group.kind), size: 9, weight: .bold, color: color)
        initials.alignment = .center
        initials.translatesAutoresizingMaskIntoConstraints = false
        badge.addSubview(initials)

        // A session's name can be long ("my-app · Fix the login redirect"):
        // the title shortens, never the popover's width.
        let project = label(group.title, size: 13, weight: .semibold, color: .labelColor)
        project.lineBreakMode = .byTruncatingTail
        project.toolTip = group.title
        project.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let metadata = label(metadataText(for: group), size: 11, color: .secondaryLabelColor)
        metadata.lineBreakMode = .byTruncatingTail
        metadata.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let details = detailLines(for: group).map { line -> NSTextField in
            let field = label(line.text, size: 11, color: line.color)
            field.lineBreakMode = .byTruncatingTail
            field.toolTip = line.toolTip
            field.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            return field
        }
        let textStack = NSStackView(views: [project, metadata] + details)
        textStack.orientation = .vertical
        textStack.alignment = .leading
        textStack.spacing = 2
        textStack.translatesAutoresizingMaskIntoConstraints = false

        let state = label(statusText(for: group), size: 11, weight: .medium, color: color)
        state.alignment = .right
        state.translatesAutoresizingMaskIntoConstraints = false
        state.setContentCompressionResistancePriority(.required, for: .horizontal)

        row.addSubview(badge)
        row.addSubview(textStack)
        row.addSubview(state)
        NSLayoutConstraint.activate([
            row.heightAnchor.constraint(greaterThanOrEqualToConstant: 48),
            badge.leadingAnchor.constraint(equalTo: row.leadingAnchor, constant: 10),
            badge.topAnchor.constraint(equalTo: row.topAnchor, constant: 12),
            badge.widthAnchor.constraint(equalToConstant: 24),
            badge.heightAnchor.constraint(equalToConstant: 24),
            initials.leadingAnchor.constraint(equalTo: badge.leadingAnchor),
            initials.trailingAnchor.constraint(equalTo: badge.trailingAnchor),
            initials.centerYAnchor.constraint(equalTo: badge.centerYAnchor),
            textStack.leadingAnchor.constraint(equalTo: badge.trailingAnchor, constant: 10),
            textStack.topAnchor.constraint(equalTo: row.topAnchor, constant: 8),
            {
                // Grows with the detail lines; the 48pt minimum wins for a
                // plain two-line row.
                let fit = row.bottomAnchor.constraint(equalTo: textStack.bottomAnchor, constant: 8)
                fit.priority = .defaultHigh
                return fit
            }(),
            state.leadingAnchor.constraint(greaterThanOrEqualTo: textStack.trailingAnchor, constant: 8),
            state.trailingAnchor.constraint(equalTo: row.trailingAnchor, constant: -10),
            state.centerYAnchor.constraint(equalTo: badge.centerYAnchor),
        ])

        let tasks = group.tasks
        if !tasks.isEmpty {
            let pids = group.instances.map(\.pid)
            let stop = ActionButton(title: "Stop") { [weak self] in
                self?.onStopTasks?(pids)
            }
            stop.bezelStyle = .rounded
            stop.controlSize = .small
            stop.font = NSFont.systemFont(ofSize: 11)
            stop.toolTip = tasks.count == 1
                ? "Stop this command"
                : "Stop these \(tasks.count) commands"
            stop.translatesAutoresizingMaskIntoConstraints = false
            row.addSubview(stop)
            NSLayoutConstraint.activate([
                stop.trailingAnchor.constraint(equalTo: row.trailingAnchor, constant: -10),
                stop.bottomAnchor.constraint(equalTo: row.bottomAnchor, constant: -8),
                stop.leadingAnchor.constraint(greaterThanOrEqualTo: textStack.trailingAnchor, constant: 8),
            ])
        }
        return row
    }

    /// Why the agent is waiting and what it is still running, under the
    /// project name. Without these a "Needs you" or a busy idle session is a
    /// mystery until its terminal is opened.
    private func detailLines(for group: AgentGroup) -> [(text: String, color: NSColor, toolTip: String)] {
        var lines: [(text: String, color: NSColor, toolTip: String)] = []
        if group.state == .attention, let reason = group.attentionReason, !reason.isEmpty {
            lines.append((reason, .systemOrange, reason))
        }
        if let note = group.resumeNote, !note.isEmpty {
            lines.append(("⟳ \(note)", .systemBlue, note))
        }
        let tasks = group.tasks
        let shown = tasks.count > 2 ? 1 : tasks.count
        for task in tasks.prefix(shown) {
            lines.append(("▸ \(task.command)", .secondaryLabelColor, task.command))
        }
        if tasks.count > shown {
            let rest = tasks.dropFirst(shown).map(\.command).joined(separator: "\n")
            lines.append(("▸ +\(tasks.count - shown) more commands", .secondaryLabelColor, rest))
        }
        return lines
    }

    private func makeEmptyState() -> NSView {
        let container = NSView()
        let title = label("No agents running", size: 13, weight: .semibold, color: .labelColor)
        let detail = label(
            "Projects appear here when Claude Code, Codex, or Hermes starts.",
            size: 11,
            color: .secondaryLabelColor
        )
        detail.maximumNumberOfLines = 2
        detail.alignment = .center
        let stack = NSStackView(views: [title, detail])
        stack.orientation = .vertical
        stack.alignment = .centerX
        stack.spacing = 5
        stack.translatesAutoresizingMaskIntoConstraints = false
        container.addSubview(stack)
        NSLayoutConstraint.activate([
            container.heightAnchor.constraint(equalToConstant: 110),
            stack.centerXAnchor.constraint(equalTo: container.centerXAnchor),
            stack.centerYAnchor.constraint(equalTo: container.centerYAnchor),
            stack.widthAnchor.constraint(lessThanOrEqualTo: container.widthAnchor, constant: -30),
        ])
        return container
    }

    private func makeSleepOverrideRow(for list: InstanceList) -> NSView {
        let row = NSView()

        let control = NSSegmentedControl(
            labels: ["Force sleep", "Sleep when done", "Auto", "Force awake"],
            trackingMode: .selectOne,
            target: self,
            action: #selector(sleepOverrideChanged(_:))
        )
        control.controlSize = .small
        control.segmentDistribution = .fillProportionally
        control.setToolTip("Never keep the Mac awake, even while agents work", forSegment: 0)
        control.setToolTip(
            "Keep the Mac awake while agents work, then put it to sleep once they are all done and you have stepped away. An optional time limit makes it sleep then even if agents still work. Returns to Auto afterwards.",
            forSegment: 1)
        control.setToolTip("Keep the Mac awake while agents work", forSegment: 2)
        control.setToolTip("Keep the Mac awake even when no agent is working", forSegment: 3)
        switch list.force {
        case .sleep: control.selectedSegment = 0
        case .whenDone: control.selectedSegment = 1
        case .auto: control.selectedSegment = 2
        case .awake: control.selectedSegment = 3
        }
        control.setAccessibilityLabel("Sleep override")
        control.translatesAutoresizingMaskIntoConstraints = false

        row.addSubview(control)
        NSLayoutConstraint.activate([
            control.leadingAnchor.constraint(equalTo: row.leadingAnchor, constant: 18),
            control.trailingAnchor.constraint(equalTo: row.trailingAnchor, constant: -18),
        ])
        guard list.force == .whenDone else {
            control.centerYAnchor.constraint(equalTo: row.centerYAnchor).isActive = true
            return row
        }

        let limit = makeSleepLimitLine(sleepBy: list.sleepBy)
        limit.translatesAutoresizingMaskIntoConstraints = false
        row.addSubview(limit)
        NSLayoutConstraint.activate([
            control.topAnchor.constraint(equalTo: row.topAnchor, constant: 12),
            limit.leadingAnchor.constraint(equalTo: control.leadingAnchor),
            limit.topAnchor.constraint(equalTo: control.bottomAnchor, constant: 8),
        ])
        return row
    }

    static let sleepLimitChoices: [(title: String, minutes: Int)] = [
        ("never", 0), ("in 30 min", 30), ("in 1 h", 60), ("in 1 h 30", 90),
        ("in 2 h", 120), ("in 3 h", 180), ("in 4 h", 240), ("in 8 h", 480),
        ("in 12 h", 720),
    ]
    static let customSleepLimitTag = -1

    /// "Even if agents keep working, sleep [by 02:07 ▾]": agents polling on
    /// a schedule would otherwise keep the Mac awake all night. Picking a
    /// duration counts from now, so it also grants more time.
    private func makeSleepLimitLine(sleepBy: Date?) -> NSView {
        let caption = label("Even if agents keep working, sleep", size: 11, color: .secondaryLabelColor)
        let menu = NSPopUpButton(frame: .zero, pullsDown: true)
        menu.controlSize = .small
        menu.font = NSFont.systemFont(ofSize: 11)
        let title = sleepBy.map {
            "by \(DateFormatter.localizedString(from: $0, dateStyle: .none, timeStyle: .short))"
        } ?? "never"
        menu.addItem(withTitle: title)
        for choice in Self.sleepLimitChoices {
            menu.addItem(withTitle: choice.title)
            menu.lastItem?.tag = choice.minutes
        }
        menu.menu?.addItem(.separator())
        menu.addItem(withTitle: "Custom…")
        menu.lastItem?.tag = Self.customSleepLimitTag
        menu.target = self
        menu.action = #selector(sleepLimitChanged(_:))
        menu.setAccessibilityLabel("Sleep time limit")

        let line = NSStackView(views: [caption, menu])
        line.orientation = .horizontal
        line.alignment = .centerY
        line.spacing = 4
        return line
    }

    private func makeFooter(for list: InstanceList) -> NSView {
        let footer = NSView()
        let settings = NSButton(title: "Settings", target: self, action: #selector(openSettings))
        settings.isBordered = false
        settings.font = NSFont.systemFont(ofSize: 12, weight: .medium)
        settings.image = NSImage(systemSymbolName: "gearshape", accessibilityDescription: nil)?
            .withSymbolConfiguration(.init(pointSize: 12, weight: .medium))
        settings.imagePosition = .imageLeading
        settings.translatesAutoresizingMaskIntoConstraints = false

        let more = NSButton(title: "•••", target: self, action: #selector(openMore(_:)))
        more.isBordered = false
        more.font = NSFont.systemFont(ofSize: 14, weight: .semibold)
        more.toolTip = "More actions"
        more.setAccessibilityLabel("More actions")
        more.translatesAutoresizingMaskIntoConstraints = false

        footer.addSubview(settings)
        footer.addSubview(more)

        var constraints = [
            settings.leadingAnchor.constraint(equalTo: footer.leadingAnchor, constant: 12),
            settings.centerYAnchor.constraint(equalTo: footer.centerYAnchor),
            more.trailingAnchor.constraint(equalTo: footer.trailingAnchor, constant: -12),
            more.centerYAnchor.constraint(equalTo: footer.centerYAnchor),
        ]

        // Shown only while a background check has an update waiting.
        if updateAvailable {
            let update = NSButton(
                title: "",
                target: self,
                action: #selector(installUpdate)
            )
            update.isBordered = false
            update.image = NSImage(
                systemSymbolName: "arrow.down.to.line",
                accessibilityDescription: "Update Ready!"
            )?.withSymbolConfiguration(
                .init(pointSize: 13, weight: .semibold)
            )
            update.contentTintColor = .systemGreen
            update.toolTip = "Update Ready!"
            update.setAccessibilityLabel("Update Ready!")
            update.translatesAutoresizingMaskIntoConstraints = false
            footer.addSubview(update)
            constraints += [
                update.trailingAnchor.constraint(equalTo: more.leadingAnchor, constant: -14),
                update.centerYAnchor.constraint(equalTo: footer.centerYAnchor),
            ]
        }

        if !list.hooksInstalled {
            let hooks = NSButton(
                title: "Install agent hooks",
                target: self,
                action: #selector(installHooks)
            )
            hooks.bezelStyle = .rounded
            hooks.controlSize = .small
            hooks.translatesAutoresizingMaskIntoConstraints = false
            footer.addSubview(hooks)
            constraints += [
                hooks.centerXAnchor.constraint(equalTo: footer.centerXAnchor),
                hooks.centerYAnchor.constraint(equalTo: footer.centerYAnchor),
            ]
        }

        NSLayoutConstraint.activate(constraints)
        return footer
    }

    private func statusPill(for list: InstanceList) -> NSView {
        let text: String
        let color: NSColor
        if list.thermalWarning {
            text = "THERMAL"
            color = .systemRed
        } else if list.lowBattery {
            text = "LOW BATTERY"
            color = .systemRed
        } else if list.force == .awake {
            text = "FORCED AWAKE"
            color = .systemIndigo
        } else if list.force == .sleep {
            text = "FORCED SLEEP"
            color = .systemOrange
        } else if list.force == .whenDone, let sleepBy = list.sleepBy {
            text = "SLEEP BY \(DateFormatter.localizedString(from: sleepBy, dateStyle: .none, timeStyle: .short))"
            color = .systemTeal
        } else if list.force == .whenDone {
            text = "SLEEP WHEN DONE"
            color = .systemTeal
        } else if list.sleepDisabled {
            text = "MAC AWAKE"
            color = .systemGreen
        } else if !list.manualEnabled {
            text = "PREVENTION OFF"
            color = .systemOrange
        } else {
            text = "READY"
            color = .secondaryLabelColor
        }

        let pill = NSView()
        pill.wantsLayer = true
        pill.layer?.cornerRadius = 10
        pill.layer?.backgroundColor = color.withAlphaComponent(0.13).cgColor
        let textLabel = label(text, size: 9, weight: .bold, color: color)
        textLabel.translatesAutoresizingMaskIntoConstraints = false
        pill.addSubview(textLabel)
        NSLayoutConstraint.activate([
            textLabel.leadingAnchor.constraint(equalTo: pill.leadingAnchor, constant: 9),
            textLabel.trailingAnchor.constraint(equalTo: pill.trailingAnchor, constant: -9),
            textLabel.topAnchor.constraint(equalTo: pill.topAnchor, constant: 5),
            textLabel.bottomAnchor.constraint(equalTo: pill.bottomAnchor, constant: -5),
        ])
        return pill
    }

    private func separator() -> NSBox {
        let rule = NSBox()
        rule.boxType = .separator
        return rule
    }

    private func label(
        _ text: String,
        size: CGFloat,
        weight: NSFont.Weight = .regular,
        color: NSColor
    ) -> NSTextField {
        let field = NSTextField(labelWithString: text)
        field.font = NSFont.systemFont(ofSize: size, weight: weight)
        field.textColor = color
        field.lineBreakMode = .byTruncatingTail
        field.maximumNumberOfLines = 1
        return field
    }

    private func summaryText(for list: InstanceList) -> String {
        let waiting = list.agents(in: .attention).count
        let working = list.agents(in: .working).count
        if waiting > 0 && working > 0 {
            return "\(waiting) need you  ·  \(working) working"
        }
        if waiting > 0 {
            return "\(waiting) need you"
        }
        if working > 0 {
            return "\(working) working"
        }
        return list.agents.isEmpty ? "No agents running" : "All agents idle"
    }

    private func metadataText(for group: AgentGroup) -> String {
        var parts = [group.kind]
        if !group.branch.isEmpty {
            parts.append(group.branch)
        }
        if showsProfiles, let profile = group.profile {
            parts.append(profile)
        }
        if group.instances.count > 1 {
            parts.append("\(group.instances.count) sessions")
        }
        return parts.joined(separator: "  ·  ")
    }

    private func statusText(for group: AgentGroup) -> String {
        if group.instances.count > 1 {
            switch group.state {
            case .attention: return "\(group.instances.count) need you"
            case .working: return "\(group.instances.count) working"
            case .idle: return "\(group.instances.count) idle"
            }
        }
        switch group.state {
        case .attention:
            return "Needs you"
        case .working:
            return group.ageSecs.map(shortDuration) ?? "Working"
        case .idle:
            return "Idle"
        }
    }

    private func shortDuration(_ seconds: Int) -> String {
        if seconds < 60 { return "\(seconds)s" }
        if seconds < 3600 { return "\(seconds / 60)m" }
        return "\(seconds / 3600)h"
    }

    private func stateColor(_ state: AgentState) -> NSColor {
        switch state {
        case .attention: return .systemOrange
        case .working: return .systemGreen
        case .idle: return .tertiaryLabelColor
        }
    }

    private func agentInitials(_ kind: String) -> String {
        if kind == "Claude Code" { return "CL" }
        if kind == "Codex" { return "CX" }
        if kind == "Hermes" { return "H" }
        return "AI"
    }

    @objc private func toggleIdle() {
        showAllIdle.toggle()
        render(currentList)
    }

    @objc private func openSettings() {
        onSettings?()
    }

    @objc private func sleepOverrideChanged(_ sender: NSSegmentedControl) {
        let mode: SleepOverride
        switch sender.selectedSegment {
        case 0: mode = .sleep
        case 1: mode = .whenDone
        case 3: mode = .awake
        default: mode = .auto
        }
        onSleepOverride?(mode)
    }

    @objc private func sleepLimitChanged(_ sender: NSPopUpButton) {
        guard let minutes = sender.selectedItem?.tag else { return }
        if minutes == Self.customSleepLimitTag {
            onSleepLimitCustom?()
            return
        }
        onSleepLimit?(minutes == 0 ? nil : minutes)
    }

    @objc private func installHooks() {
        onInstallHooks?()
    }

    @objc private func installUpdate() {
        onInstallUpdate?()
    }

    @objc private func openMore(_ sender: NSButton) {
        onMore?(sender)
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    private var statusItem: NSStatusItem?
    private var agentProcess: Process?
    private let popover = NSPopover()
    private let popoverController = AgentPopoverViewController()
    private var latestList = InstanceList.empty
    private var isRefreshing = false
    private var refreshPopoverOnNextList = false
    private var refreshRequestedWhileFetching = false
    /// A force/time-limit write in flight, overlaid on snapshots fetched
    /// before it lands; `overrideWrites` lets only the newest one clear it.
    private var pendingOverride: (force: SleepOverride, sleepBy: Date?)?
    private var overrideWrites = 0
    private let forceAwakeQueue = DispatchQueue(label: "asp.forceawake")
    /// A background check found an update; the popover shows a badge for it.
    private var updateAvailable = false
    private var permissionsWindow: NSWindow?
    private var permissionsTimer: Timer?
    private var lastAccessibilityGranted = false
    /// The popover is about to open from a hidden icon.
    private var isReopening = false
    private var isInstalling = false
    private var isUninstalling = false
    private var statusRefreshTimer: Timer?
    private var hotKeyHandler: EventHandlerRef?
    private var hotKeyActive: EventHotKeyRef?
    private var hotKeyInactive: EventHotKeyRef?
    private let hotKeySignature: OSType = 0x61737021 // 'asp!'
    private let hotKeyQueue = DispatchQueue(label: "asp.hotkeys")
    private var activeIndex = 0
    private var inactiveIndex = 0
    private let statusRefreshInterval: TimeInterval = 2.0
    private let isPreview = ProcessInfo.processInfo.environment["ASP_UI_PREVIEW"] == "1"
    private lazy var updateDriver = UpdateDriver(windowsDelegate: self)
    private lazy var updater = SPUUpdater(
        hostBundle: .main,
        applicationBundle: .main,
        userDriver: updateDriver,
        delegate: updateDriver
    )
    private static let dataDirectory = FileManager.default.homeDirectoryForCurrentUser
        .appendingPathComponent("Library/Application Support/AgentsSleepPreventer")

    func applicationDidFinishLaunching(_ notification: Notification) {
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)

        if !isPreview && relocateToApplicationsIfNeeded() {
            return
        }

        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        if let button = item.button {
            button.title = "Zz"
            button.target = self
            button.action = #selector(togglePopover(_:))
            button.sendAction(on: [.leftMouseUp])
            button.toolTip = "Agent Session Pilot"
        }
        statusItem = item

        popover.delegate = self
        popover.contentViewController = popoverController
        popover.behavior = isPreview ? .applicationDefined : .transient
        popover.animates = true
        popoverController.onFocus = { [weak self] pid in
            self?.popover.performClose(nil)
            self?.focusPid(pid)
        }
        popoverController.onStopTasks = { [weak self] pids in
            self?.stopTasks(of: pids)
        }
        popoverController.onSettings = { [weak self] in
            self?.popover.performClose(nil)
            self?.openSettings()
        }
        popoverController.onInstallHooks = { [weak self] in
            self?.popover.performClose(nil)
            self?.showInstallDialog()
        }
        popoverController.onMore = { [weak self] button in
            self?.showMoreMenu(from: button)
        }
        popoverController.onSleepOverride = { [weak self] mode in
            self?.setSleepOverride(mode)
        }
        popoverController.onSleepLimit = { [weak self] minutes in
            self?.setSleepOverride(
                .whenDone,
                within: minutes.map { "\($0)m" },
                expectedSleepBy: minutes.map { Date().addingTimeInterval(TimeInterval($0 * 60)) })
        }
        popoverController.onSleepLimitCustom = { [weak self] in
            self?.promptCustomSleepLimit()
        }
        popoverController.onInstallUpdate = { [weak self] in
            self?.showPendingUpdate()
        }

        if isPreview {
            apply(previewList())
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) {
                NSApp.activate(ignoringOtherApps: true)
                self.showPopover()
            }
            return
        }

        do {
            try updater.start()
        } catch {
            NSLog("Failed to start the updater: \(error)")
        }
        startAgent()
        registerHotKeys()
        refreshMenu()
        startStatusRefreshTimer()
        promptInstallHooksIfNeeded()
        if !allPermissionsGranted() {
            showPermissionsPanel()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        statusRefreshTimer?.invalidate()
        permissionsTimer?.invalidate()
        if !isPreview {
            unregisterHotKeys()
            stopAgent()
        }
    }

    /// The app opened again (Finder, Spotlight) while its icon is hidden: the
    /// icon and its popover, until that one closes.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        guard latestList.menuIcon == false, !popover.isShown else { return true }
        isReopening = true
        updateStatusVisibility()
        // Once the menu bar has made room for the icon it hangs from.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) {
            self.showPopover()
            self.isReopening = false
            self.refreshMenu()
        }
        return false
    }

    private func updateStatusVisibility() {
        guard let shown = latestList.menuIcon else { return }
        let visible = shown || popover.isShown || isReopening
        if statusItem?.isVisible != visible {
            statusItem?.isVisible = visible
        }
    }

    @objc private func togglePopover(_ sender: NSStatusBarButton) {
        if popover.isShown {
            popover.performClose(sender)
            return
        }
        showPopover()
        refreshMenu()
    }

    private func showPopover() {
        guard let button = statusItem?.button else { return }
        _ = popoverController.view
        popoverController.render(latestList)
        popover.contentSize = popoverController.preferredContentSize
        popover.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
        popoverController.view.window?.makeFirstResponder(nil)
    }

    @objc private func quit() {
        NSApp.terminate(nil)
    }

    private static let repositoryURL = URL(string: "https://github.com/CharlonTank/agents-sleep-preventer")!

    @objc private func toggleAutoResume() {
        runSettingCommand(["auto-resume", latestList.autoResume ? "off" : "on"])
    }

    @objc private func toggleMenuIcon() {
        guard latestList.menuIcon != false else {
            runSettingCommand(["menu-icon", "on"])
            return
        }
        popover.performClose(nil)
        NSApp.activate(ignoringOtherApps: true)
        let alert = NSAlert()
        alert.messageText = "Hide ASP from the menu bar?"
        alert.informativeText = "It keeps working as before. To reach this menu, or see that an update is available, open Agent Session Pilot again from Applications or Spotlight."
        alert.addButton(withTitle: "Hide")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        runSettingCommand(["menu-icon", "off"])
    }

    private static let bedtimeChoices = ["22:00", "23:00", "00:00", "01:00", "02:00", "03:00"]
    private static let lowBatteryChoices = [5, 10, 15, 20]

    private func bedtimeMenuItem() -> NSMenuItem {
        let current = latestList.bedtime
        let item = NSMenuItem(
            title: "Nightly Sleep: \(current ?? "Off")", action: nil, keyEquivalent: "")
        item.toolTip = "Every night from this time, the Mac goes to sleep as soon as nobody is using it, even with agents still working."
        let submenu = NSMenu()
        var choices = ["off"] + Self.bedtimeChoices
        if let current, !choices.contains(current) {
            choices.append(current)
        }
        for choice in choices {
            let choiceItem = NSMenuItem(
                title: choice == "off" ? "Off" : choice,
                action: #selector(setBedtimeAction(_:)),
                keyEquivalent: "")
            choiceItem.target = self
            choiceItem.representedObject = choice
            choiceItem.state = choice == (current ?? "off") ? .on : .off
            submenu.addItem(choiceItem)
        }
        submenu.addItem(.separator())
        let custom = NSMenuItem(
            title: "Custom…", action: #selector(promptCustomBedtime), keyEquivalent: "")
        custom.target = self
        submenu.addItem(custom)
        item.submenu = submenu
        return item
    }

    private func lowBatteryMenuItem() -> NSMenuItem {
        let current = latestList.lowBatterySleep
        let item = NSMenuItem(
            title: "Sleep on Low Battery: \(current.map { "\($0)%" } ?? "Off")",
            action: nil, keyEquivalent: "")
        item.toolTip = "On battery at or below this charge, agents no longer keep the Mac awake and it sleeps as soon as nobody is using it."
        let submenu = NSMenu()
        var choices: [Int?] = [nil] + Self.lowBatteryChoices.map { $0 }
        if let current, !Self.lowBatteryChoices.contains(current) {
            choices.append(current)
        }
        for choice in choices {
            let choiceItem = NSMenuItem(
                title: choice.map { "\($0)%" } ?? "Off",
                action: #selector(setLowBatterySleepAction(_:)),
                keyEquivalent: "")
            choiceItem.target = self
            choiceItem.representedObject = choice.map(String.init) ?? "off"
            choiceItem.state = choice == current ? .on : .off
            submenu.addItem(choiceItem)
        }
        item.submenu = submenu
        return item
    }

    @objc private func setBedtimeAction(_ sender: NSMenuItem) {
        guard let value = sender.representedObject as? String else { return }
        runSettingCommand(["bedtime", value])
    }

    /// "Custom…": the user types any time of day (23:30, 2h, 1am).
    @objc private func promptCustomBedtime() {
        popover.performClose(nil)
        NSApp.activate(ignoringOtherApps: true)
        let alert = NSAlert()
        alert.messageText = "Put the Mac to sleep every night at…"
        alert.informativeText = "From this time on, the Mac sleeps as soon as nobody is using it, even with agents still working: 23:30, 2h, 1am."
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 220, height: 24))
        field.placeholderString = "23:30"
        alert.accessoryView = field
        alert.addButton(withTitle: "Set")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = field
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        let text = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        runSettingCommand(["bedtime", text]) {
            self.showAlert(
                "Couldn't set the nightly sleep",
                "\"\(text)\" isn't a time ASP understands. Try 23:30, 2h or 1am.")
        }
    }

    @objc private func setLowBatterySleepAction(_ sender: NSMenuItem) {
        guard let value = sender.representedObject as? String else { return }
        runSettingCommand(["low-battery", value])
    }

    /// Runs `asp <arguments>` off the main thread, then refreshes the menu.
    private func runSettingCommand(_ arguments: [String], onFailure: (() -> Void)? = nil) {
        if isPreview { return }
        let cliPath = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")

        DispatchQueue.global(qos: .userInitiated).async {
            let process = Process()
            process.executableURL = cliPath
            process.arguments = arguments
            process.standardOutput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            var succeeded = false
            do {
                try process.run()
                process.waitUntilExit()
                succeeded = process.terminationStatus == 0
            } catch {
                NSLog("Failed to run asp \(arguments.joined(separator: " ")): \(error)")
            }
            DispatchQueue.main.async {
                self.refreshMenu()
                if !succeeded {
                    onFailure?()
                }
            }
        }
    }

    @objc private func openGitHubIssue() {
        NSWorkspace.shared.open(Self.repositoryURL.appendingPathComponent("issues/new"))
    }

    @objc private func openGitHubRepository() {
        NSWorkspace.shared.open(Self.repositoryURL)
    }

    @objc private func openLogs() {
        let logDir = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Logs/AgentsSleepPreventer")
        NSWorkspace.shared.open(logDir)
    }

    @objc private func openDictationHistory() {
        popover.performClose(nil)
        let dir = Self.dataDirectory
        let file = dir.appendingPathComponent("dictation-history.txt")
        if !FileManager.default.fileExists(atPath: file.path) {
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try? "".write(to: file, atomically: true, encoding: .utf8)
        }
        NSWorkspace.shared.open(file)
    }

    @objc private func openSettings() {
        let cliPath = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")

        DispatchQueue.global(qos: .userInitiated).async {
            let process = Process()
            process.executableURL = cliPath
            process.arguments = ["settings"]
            process.standardOutput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            do {
                try process.run()
                process.waitUntilExit()
            } catch {
                NSLog("Failed to open settings: \(error)")
            }
            DispatchQueue.main.async {
                self.refreshMenu()
            }
        }
    }

    private func stopTasks(of agentPids: [Int]) {
        if isPreview { return }
        let cliPath = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")

        DispatchQueue.global(qos: .userInitiated).async {
            let process = Process()
            process.executableURL = cliPath
            process.arguments = ["stop-tasks"] + agentPids.map(String.init)
            process.standardOutput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            do {
                try process.run()
                process.waitUntilExit()
            } catch {
                NSLog("Failed to stop tasks: \(error)")
            }
            DispatchQueue.main.async {
                self.refreshMenu()
            }
        }
    }

    /// Any duration the user types (`asp force --within` parses it), e.g.
    /// to let a long task run all night: 17h, 20 hours, 1h30, 45m.
    private func promptCustomSleepLimit() {
        popover.performClose(nil)
        NSApp.activate(ignoringOtherApps: true)
        let alert = NSAlert()
        alert.messageText = "Sleep even if agents keep working, in…"
        alert.informativeText = "Any duration, counted from now: 17h, 20 hours, 1h30, 45m."
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 220, height: 24))
        field.placeholderString = "17h"
        alert.accessoryView = field
        alert.addButton(withTitle: "Set")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = field
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        let text = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        setSleepOverride(.whenDone, within: text)
    }

    /// `within` (with .whenDone): sleep after that long even if agents still
    /// work, counted from now. `expectedSleepBy` only feeds the optimistic
    /// render; the next list shows the time the CLI actually stored.
    private func setSleepOverride(
        _ mode: SleepOverride, within: String? = nil, expectedSleepBy: Date? = nil
    ) {
        // Optimistic local update so intermediate renders keep the new state;
        // apply() overlays pendingOverride onto snapshots fetched before the
        // CLI write lands.
        let sleepBy = expectedSleepBy
        latestList = latestList.withForce(mode, sleepBy: sleepBy)
        pendingOverride = (mode, sleepBy)
        overrideWrites += 1
        let write = overrideWrites
        updateStatusTitle(with: latestList)
        if isPreview {
            popoverController.render(latestList)
            popover.contentSize = popoverController.preferredContentSize
            pendingOverride = nil
            return
        }

        let cliPath = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")
        // Serial queue: rapid clicks must reach the CLI in order, each
        // load-modify-save finishing before the next starts.
        forceAwakeQueue.async {
            let process = Process()
            process.executableURL = cliPath
            process.arguments = ["force", mode.rawValue]
                + (within.map { ["--within", $0] } ?? [])
            process.standardOutput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            var succeeded = false
            do {
                try process.run()
                process.waitUntilExit()
                succeeded = process.terminationStatus == 0
            } catch {
                NSLog("Failed to set force mode: \(error)")
            }
            DispatchQueue.main.async {
                // Only the newest click's completion clears the overlay
                if self.overrideWrites == write {
                    self.pendingOverride = nil
                }
                self.refreshMenu()
                if !succeeded, let within {
                    self.showAlert(
                        "Couldn't set the time limit",
                        "\"\(within)\" isn't a duration ASP understands. Try 17h, 20 hours, 1h30 or 45m.")
                }
            }
        }
    }

    private func startAgent() {
        guard agentProcess == nil else { return }
        let agentURL = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")

        let process = Process()
        process.executableURL = agentURL
        process.arguments = ["agent"]
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice

        do {
            try process.run()
            agentProcess = process
        } catch {
            NSLog("Failed to start asp agent: \(error)")
        }
    }

    private func stopAgent() {
        guard let process = agentProcess else { return }
        if process.isRunning {
            process.terminate()
            process.waitUntilExit()
        }
        agentProcess = nil
    }

    @objc private func installHooksAction() {
        showInstallDialog()
    }

    @objc private func uninstallAction() {
        showUninstallDialog()
    }

    private func refreshMenu(updatePopover: Bool = true) {
        refreshPopoverOnNextList = refreshPopoverOnNextList || updatePopover
        if isRefreshing {
            // Re-fetch once the in-flight fetch lands: its snapshot may
            // predate the write that motivated this request (e.g. the
            // force-awake toggle) and must not be the final word.
            refreshRequestedWhileFetching = true
            return
        }
        isRefreshing = true
        DispatchQueue.global(qos: .background).async {
            let list = self.fetchInstanceList()
            DispatchQueue.main.async {
                let shouldUpdatePopover = self.refreshPopoverOnNextList
                self.refreshPopoverOnNextList = false
                self.apply(list, updatePopover: shouldUpdatePopover)
                self.isRefreshing = false
                if self.refreshRequestedWhileFetching {
                    self.refreshRequestedWhileFetching = false
                    self.refreshMenu(updatePopover: shouldUpdatePopover)
                }
            }
        }
    }

    private func startStatusRefreshTimer() {
        statusRefreshTimer?.invalidate()
        let timer = Timer(
            timeInterval: statusRefreshInterval,
            repeats: true
        ) { [weak self] _ in
            self?.refreshMenu(updatePopover: false)
            self?.takeUpdateRequest()
        }
        statusRefreshTimer = timer
        RunLoop.main.add(timer, forMode: .common)
    }

    private func apply(_ list: InstanceList, updatePopover: Bool = true) {
        var list = list
        if let pending = pendingOverride {
            // A force write is in flight; this snapshot may predate it
            list = list.withForce(pending.force, sleepBy: pending.sleepBy)
        }
        latestList = list
        updateStatusTitle(with: list)
        updateStatusVisibility()
        if updatePopover && popover.isShown {
            popoverController.render(list)
            popover.contentSize = popoverController.preferredContentSize
        }
    }

    private func fetchInstanceList() -> InstanceList {
        let agentURL = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")

        let process = Process()
        process.executableURL = agentURL
        process.arguments = ["list"]
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice

        do {
            try process.run()
        } catch {
            return .empty
        }

        // Read while it runs: waiting first deadlocks once the list outgrows
        // the pipe buffer (asp blocks in write, waitUntilExit never returns,
        // and no refresh ever runs again). The watchdog bounds a hung list.
        let watchdog = DispatchWorkItem {
            if process.isRunning { process.terminate() }
        }
        DispatchQueue.global().asyncAfter(deadline: .now() + 15, execute: watchdog)
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        watchdog.cancel()
        let hooksInstalled = isHooksInstalled()

        guard process.terminationStatus == 0 else {
            return InstanceList(
                agents: [], activeCount: 0, hooksInstalled: hooksInstalled, sleepDisabled: false,
                manualEnabled: true, force: .auto, thermalWarning: false)
        }

        guard
            let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return InstanceList(
                agents: [], activeCount: 0, hooksInstalled: hooksInstalled, sleepDisabled: false,
                manualEnabled: true, force: .auto, thermalWarning: false)
        }

        let agents = parseAgents(from: json)
        let activeCount = (json["active"] as? [Any])?.count
            ?? agents.filter { $0.state == .working }.count

        let sleepDisabled = (json["sleep_disabled"] as? NSNumber)?.boolValue ?? false
        let manualEnabled = (json["manual_enabled"] as? NSNumber)?.boolValue ?? true
        let force = (json["force"] as? String).flatMap(SleepOverride.init(rawValue:)) ?? .auto
        let thermalWarning = (json["thermal_warning"] as? NSNumber)?.boolValue ?? false
        let sleepBy = (json["sleep_by"] as? NSNumber)
            .map { Date(timeIntervalSince1970: $0.doubleValue) }
        let autoResume = (json["auto_resume"] as? NSNumber)?.boolValue ?? true
        let bedtime = json["bedtime"] as? String
        let lowBatterySleep = (json["low_battery_sleep"] as? NSNumber)?.intValue
        let lowBattery = (json["low_battery"] as? NSNumber)?.boolValue ?? false
        let profiles = (json["profiles"] as? [[String: Any]] ?? []).compactMap { item -> ProfileInfo? in
            guard let name = item["name"] as? String else { return nil }
            return ProfileInfo(
                name: name,
                dir: item["dir"] as? String ?? "",
                account: item["account"] as? String,
                sessions: (item["sessions"] as? NSNumber)?.intValue ?? 0
            )
        }

        return InstanceList(
            agents: agents, activeCount: activeCount, hooksInstalled: hooksInstalled,
            sleepDisabled: sleepDisabled, manualEnabled: manualEnabled,
            force: force, thermalWarning: thermalWarning, sleepBy: sleepBy,
            autoResume: autoResume, bedtime: bedtime, lowBatterySleep: lowBatterySleep,
            lowBattery: lowBattery, profiles: profiles,
            menuIcon: (json["menu_icon"] as? NSNumber)?.boolValue)
    }

    private func parseAgents(from json: [String: Any]) -> [AgentInstance] {
        if let array = json["agents"] as? [[String: Any]] {
            return array.compactMap { item in
                guard
                    let pid = (item["pid"] as? NSNumber)?.intValue,
                    let stateText = item["state"] as? String,
                    let state = AgentState(rawValue: stateText)
                else {
                    return nil
                }

                let rawProject = (item["project"] as? String ?? "")
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                let project = rawProject.isEmpty || rawProject == "unknown"
                    ? "Unknown project"
                    : rawProject
                let tasks = (item["tasks"] as? [[String: Any]] ?? []).compactMap { task -> AgentTask? in
                    guard
                        let pid = (task["pid"] as? NSNumber)?.intValue,
                        let command = task["command"] as? String
                    else { return nil }
                    return AgentTask(pid: pid, command: command)
                }
                return AgentInstance(
                    pid: pid,
                    kind: item["kind"] as? String ?? "Agent",
                    project: project,
                    branch: item["branch"] as? String ?? "",
                    cwd: item["cwd"] as? String ?? "",
                    state: state,
                    ageSecs: (item["age_secs"] as? NSNumber)?.intValue,
                    attentionReason: item["attention_reason"] as? String,
                    resumeNote: item["resume_note"] as? String,
                    tasks: tasks,
                    name: item["name"] as? String,
                    profile: item["profile"] as? String
                )
            }
        }

        // Compatibility with 4.2.0 while a newly built Swift app and CLI are
        // briefly mixed during local testing.
        var agents: [AgentInstance] = []
        var seen = Set<Int>()
        for item in json["active"] as? [[String: Any]] ?? [] {
            guard let pid = (item["pid"] as? NSNumber)?.intValue, seen.insert(pid).inserted else {
                continue
            }
            let identity = projectIdentity(from: item["location"] as? String ?? "")
            let attention = (item["attention"] as? NSNumber)?.boolValue ?? false
            agents.append(AgentInstance(
                pid: pid,
                kind: item["kind"] as? String ?? "Agent",
                project: identity.project,
                branch: identity.branch,
                cwd: "",
                state: attention ? .attention : .working,
                ageSecs: (item["age_secs"] as? NSNumber)?.intValue
            ))
        }
        for item in json["inactive"] as? [[String: Any]] ?? [] {
            guard let pid = (item["pid"] as? NSNumber)?.intValue, seen.insert(pid).inserted else {
                continue
            }
            let identity = projectIdentity(from: item["location"] as? String ?? "")
            let attention = (item["attention"] as? NSNumber)?.boolValue ?? false
            agents.append(AgentInstance(
                pid: pid,
                kind: item["kind"] as? String ?? "Agent",
                project: identity.project,
                branch: identity.branch,
                cwd: "",
                state: attention ? .attention : .idle,
                ageSecs: nil
            ))
        }
        for value in json["inactive"] as? [NSNumber] ?? [] {
            let pid = value.intValue
            guard seen.insert(pid).inserted else { continue }
            agents.append(AgentInstance(
                pid: pid,
                kind: "Agent",
                project: "Unknown project",
                branch: "",
                cwd: "",
                state: .idle,
                ageSecs: nil
            ))
        }
        return agents
    }

    private func projectIdentity(from location: String) -> (project: String, branch: String) {
        let marker = " git:("
        if let markerRange = location.range(of: marker), location.hasSuffix(")") {
            let project = String(location[..<markerRange.lowerBound])
            let branchStart = markerRange.upperBound
            let branch = String(location[branchStart..<location.index(before: location.endIndex)])
            return (project.isEmpty ? "Unknown project" : project, branch)
        }
        let project = location.isEmpty || location == "unknown" ? "Unknown project" : location
        return (project, "")
    }

    private func updateStatusTitle(with list: InstanceList) {
        guard let button = statusItem?.button else {
            return
        }
        button.image = nil
        // Under a thermal warning the CLI releases the sleep assertion even
        // when forced, so the title must not claim the Mac is kept awake.
        let forcedAwake = list.force == .awake && !list.thermalWarning
        if forcedAwake && list.activeCount == 0 {
            button.title = "ON"
            button.setAccessibilityLabel("Force keep awake enabled")
        } else if list.sleepDisabled || forcedAwake {
            let count = max(list.activeCount, 1)
            button.title = "ON \(count)"
            let noun = count == 1 ? "agent" : "agents"
            button.setAccessibilityLabel("\(count) \(noun) keeping the Mac awake")
        } else {
            button.title = "Zz"
            button.setAccessibilityLabel("No agents keeping the Mac awake")
        }
    }

    private func showMoreMenu(from button: NSButton) {
        let menu = NSMenu()
        let hooksTitle = latestList.hooksInstalled
            ? "Reinstall Agent Hooks..."
            : "Install Agent Hooks..."
        let hooks = NSMenuItem(
            title: hooksTitle,
            action: #selector(installHooksAction),
            keyEquivalent: "i"
        )
        hooks.target = self
        menu.addItem(hooks)

        let history = NSMenuItem(
            title: "Dictation History",
            action: #selector(openDictationHistory),
            keyEquivalent: "h"
        )
        history.target = self
        menu.addItem(history)

        let permissions = NSMenuItem(
            title: "Permissions...",
            action: #selector(showPermissionsPanelAction),
            keyEquivalent: ""
        )
        permissions.target = self
        menu.addItem(permissions)

        let updates = NSMenuItem(
            title: "Check for Updates...",
            action: #selector(checkForUpdates(_:)),
            keyEquivalent: ""
        )
        updates.target = self
        menu.addItem(updates)

        let autoResume = NSMenuItem(
            title: "Auto-Resume After Network Drops",
            action: #selector(toggleAutoResume),
            keyEquivalent: ""
        )
        autoResume.target = self
        autoResume.state = latestList.autoResume ? .on : .off
        autoResume.toolTip = "When a network drop or an API error cuts an agent off, type \"continue\" in its terminal once the connection is back."
        menu.addItem(autoResume)
        menu.addItem(bedtimeMenuItem())
        menu.addItem(lowBatteryMenuItem())
        let menuIcon = NSMenuItem(
            title: "Show in Menu Bar",
            action: #selector(toggleMenuIcon),
            keyEquivalent: ""
        )
        menuIcon.target = self
        menuIcon.state = latestList.menuIcon == false ? .off : .on
        menu.addItem(menuIcon)
        menu.addItem(.separator())

        let issue = NSMenuItem(
            title: "Report an Issue...",
            action: #selector(openGitHubIssue),
            keyEquivalent: ""
        )
        issue.target = self
        menu.addItem(issue)
        let source = NSMenuItem(
            title: "View Source on GitHub",
            action: #selector(openGitHubRepository),
            keyEquivalent: ""
        )
        source.target = self
        menu.addItem(source)
        menu.addItem(.separator())

        let logs = NSMenuItem(title: "Open Logs", action: #selector(openLogs), keyEquivalent: "l")
        logs.target = self
        menu.addItem(logs)
        let uninstall = NSMenuItem(
            title: "Uninstall...",
            action: #selector(uninstallAction),
            keyEquivalent: ""
        )
        uninstall.target = self
        menu.addItem(uninstall)
        menu.addItem(.separator())

        let quitItem = NSMenuItem(title: "Quit", action: #selector(quit), keyEquivalent: "q")
        quitItem.target = self
        menu.addItem(quitItem)
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: button.bounds.maxY + 4), in: button)
    }

    func setUpdateAvailable(_ available: Bool) {
        guard updateAvailable != available else { return }
        updateAvailable = available
        popoverController.setUpdateAvailable(available)
        if popover.isShown {
            popoverController.render(latestList)
            popover.contentSize = popoverController.preferredContentSize
        }
    }

    /// Badge clicked: bring Sparkle's pending update alert into focus.
    private func showPendingUpdate() {
        popover.performClose(nil)
        NSApp.activate(ignoringOtherApps: true)
        updater.checkForUpdates()
    }

    /// `asp update` (src/update.rs) leaves a request file and waits for the
    /// new version to run, or for the reason why it won't.
    private func takeUpdateRequest() {
        let files = FileManager.default
        let request = Self.dataDirectory.appendingPathComponent("update-request")
        guard let attributes = try? files.attributesOfItem(atPath: request.path) else { return }
        try? files.removeItem(at: request)
        // Left by a command that gave up, while the app was closed.
        guard let asked = attributes[.modificationDate] as? Date,
            asked.timeIntervalSinceNow > -30
        else { return }
        popover.performClose(nil)
        updateDriver.installWithoutWindows(updater) { reason in
            let failure = Self.dataDirectory.appendingPathComponent("update-failure")
            try? reason.write(to: failure, atomically: true, encoding: .utf8)
        }
    }

    @objc private func checkForUpdates(_ sender: Any?) {
        popover.performClose(nil)
        // As an accessory app we are never frontmost. Activating here (plus
        // in the user-driver delegate below, since Sparkle only shows its UI
        // after the feed check returns) keeps the update window from opening
        // behind everything — which looked like the first click did nothing.
        NSApp.activate(ignoringOtherApps: true)
        updater.checkForUpdates()
    }

    private func previewList() -> InstanceList {
        func agent(
            _ pid: Int,
            _ kind: String,
            _ project: String,
            _ state: AgentState,
            branch: String = "main",
            age: Int? = nil
        ) -> AgentInstance {
            AgentInstance(
                pid: pid,
                kind: kind,
                project: project,
                branch: branch,
                cwd: "/Users/charles-andreassus/projects/\(project)",
                state: state,
                ageSecs: age
            )
        }

        return InstanceList(
            agents: [
                {
                    var waiting = agent(12110, "Claude Code", "cleemo-lamdera", .attention)
                    waiting.attentionReason = "Claude needs your permission to use Bash"
                    return waiting
                }(),
                {
                    var seo = agent(16599, "Claude Code", "cleemo-lamdera", .attention)
                    seo.name = "seo"
                    seo.profile = "work"
                    return seo
                }(),
                {
                    var dev = agent(16600, "Claude Code", "cleemo-lamdera", .working, age: 300)
                    dev.name = "dev"
                    dev.profile = "work"
                    return dev
                }(),
                agent(14433, "Claude Code", "webhealth", .attention),
                agent(18206, "Claude Code", "capitole-immo-vision", .attention),
                agent(19729, "Claude Code", "thai-chess", .attention),
                agent(19959, "Claude Code", "archiscale", .attention),
                agent(25799, "Codex", "agents-sleep-preventer", .working, age: 34),
                agent(30101, "Hermes", "personal-branding", .idle),
                agent(30102, "Hermes", "declarimmo", .idle),
                agent(30103, "Hermes", "cleemo", .idle),
                agent(30104, "Hermes", "default", .idle, branch: ""),
                {
                    var polling = agent(30105, "Claude Code", "evo-hub", .working, age: 720)
                    polling.tasks = [
                        AgentTask(pid: 30106, command: "for i in $(seq 1 240); do git ls-remote lamdera refs/heads/main && exit 0; sleep 60; done"),
                        AgentTask(pid: 30107, command: "python3 server.py > server.log 2>&1"),
                    ]
                    return polling
                }(),
            ],
            activeCount: 1,
            hooksInstalled: true,
            sleepDisabled: true,
            manualEnabled: true,
            force: .auto,
            thermalWarning: false,
            profiles: [
                ProfileInfo(name: "default", dir: "~/.claude", account: "me@example.com", sessions: 8),
                ProfileInfo(name: "work", dir: "~/.claude-work", account: "me@company.example", sessions: 2),
            ]
        )
    }

    private func registerHotKeys() {
        var eventType = EventTypeSpec(
            eventClass: OSType(kEventClassKeyboard),
            eventKind: UInt32(kEventHotKeyPressed)
        )

        let installStatus = InstallEventHandler(
            GetApplicationEventTarget(),
            { _, eventRef, userData in
                guard let userData = userData else {
                    return OSStatus(noErr)
                }
                let app = Unmanaged<AppDelegate>.fromOpaque(userData).takeUnretainedValue()
                var hotKeyId = EventHotKeyID()
                let status = GetEventParameter(
                    eventRef,
                    EventParamName(kEventParamDirectObject),
                    EventParamType(typeEventHotKeyID),
                    nil,
                    MemoryLayout<EventHotKeyID>.size,
                    nil,
                    &hotKeyId
                )
                if status == noErr && hotKeyId.signature == app.hotKeySignature {
                    app.handleHotKey(id: hotKeyId.id)
                }
                return OSStatus(noErr)
            },
            1,
            &eventType,
            UnsafeMutableRawPointer(Unmanaged.passUnretained(self).toOpaque()),
            &hotKeyHandler
        )

        if installStatus != noErr {
            NSLog("Failed to install hotkey handler: \(installStatus)")
            return
        }

        let modifiers = UInt32(controlKey | optionKey | cmdKey)
        let activeId = EventHotKeyID(signature: hotKeySignature, id: 1)
        let inactiveId = EventHotKeyID(signature: hotKeySignature, id: 2)

        let activeStatus = RegisterEventHotKey(
            UInt32(kVK_ANSI_J),
            modifiers,
            activeId,
            GetApplicationEventTarget(),
            0,
            &hotKeyActive
        )
        if activeStatus != noErr {
            NSLog("Failed to register active hotkey: \(activeStatus)")
        }

        let inactiveStatus = RegisterEventHotKey(
            UInt32(kVK_ANSI_L),
            modifiers,
            inactiveId,
            GetApplicationEventTarget(),
            0,
            &hotKeyInactive
        )
        if inactiveStatus != noErr {
            NSLog("Failed to register inactive hotkey: \(inactiveStatus)")
        }
    }

    private func unregisterHotKeys() {
        if let hotKeyActive = hotKeyActive {
            UnregisterEventHotKey(hotKeyActive)
        }
        if let hotKeyInactive = hotKeyInactive {
            UnregisterEventHotKey(hotKeyInactive)
        }
        if let hotKeyHandler = hotKeyHandler {
            RemoveEventHandler(hotKeyHandler)
        }
    }

    private func handleHotKey(id: UInt32) {
        if id == 1 {
            cycleActiveInstance()
        } else if id == 2 {
            cycleInactiveInstance()
        }
    }

    private func cycleActiveInstance() {
        hotKeyQueue.async {
            let list = self.fetchInstanceList()
            let agents = list.agents.filter { $0.state != .idle }
            guard !agents.isEmpty else {
                return
            }
            let idx = self.activeIndex % agents.count
            self.activeIndex = (self.activeIndex + 1) % agents.count
            self.focusPid(agents[idx].pid)
        }
    }

    private func cycleInactiveInstance() {
        hotKeyQueue.async {
            let list = self.fetchInstanceList()
            let agents = list.agents(in: .idle)
            guard !agents.isEmpty else {
                return
            }
            let idx = self.inactiveIndex % agents.count
            self.inactiveIndex = (self.inactiveIndex + 1) % agents.count
            self.focusPid(agents[idx].pid)
        }
    }

    private func focusPid(_ pid: Int) {
        if pid <= 0 {
            return
        }

        let agentURL = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")

        DispatchQueue.global(qos: .userInitiated).async {
            let process = Process()
            process.executableURL = agentURL
            process.arguments = ["focus", String(pid)]
            process.standardOutput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            do {
                try process.run()
                process.waitUntilExit()
            } catch {
                NSLog("Failed to focus instance pid=\(pid): \(error)")
            }
        }
    }

    // MARK: - Install location
    //
    // A quarantined app opened from a DMG or ~/Downloads runs from a random
    // App Translocation path, where macOS doesn't reliably honour its
    // Accessibility grant: the switch in System Settings is on while
    // AXIsProcessTrusted() stays false. The move has to happen here, in the
    // app process, before the agent starts or any permission UI appears;
    // relaunching only the agent left this translocated instance running.

    private static let applicationsBundleURL =
        URL(fileURLWithPath: "/Applications/AgentsSleepPreventer.app")

    /// True when the copy in /Applications is being launched and this
    /// instance is about to quit.
    private func relocateToApplicationsIfNeeded() -> Bool {
        let bundleURL = Bundle.main.bundleURL.resolvingSymlinksInPath()
        guard bundleURL.pathExtension == "app",
              bundleURL.path != Self.applicationsBundleURL.path
        else { return false }

        NSApp.activate(ignoringOtherApps: true)
        let alert = NSAlert()
        alert.messageText = "Move to Applications?"
        alert.informativeText = """
            Agent Session Pilot is running from:
            \(bundleURL.path)

            From a disk image or Downloads, macOS doesn't reliably honour the Accessibility permission: the switch in System Settings can be on while dictation still has no access.

            Move it to Applications and relaunch now?
            """
        alert.addButton(withTitle: "Move & Relaunch")
        alert.addButton(withTitle: "Not Now")
        guard alert.runModal() == .alertFirstButtonReturn else { return false }

        do {
            quitOtherInstances()
            try installCopy(of: bundleURL, at: Self.applicationsBundleURL)
        } catch {
            showAlert(
                "Couldn't move the app",
                "Drag AgentsSleepPreventer.app into your Applications folder yourself, then open it from there.\n\n\(error.localizedDescription)"
            )
            return false
        }

        let configuration = NSWorkspace.OpenConfiguration()
        configuration.createsNewApplicationInstance = true
        NSWorkspace.shared.openApplication(
            at: Self.applicationsBundleURL,
            configuration: configuration
        ) { _, error in
            DispatchQueue.main.async {
                if let error {
                    self.showAlert(
                        "Moved, but couldn't relaunch",
                        "Open Agent Session Pilot from your Applications folder.\n\n\(error.localizedDescription)"
                    )
                }
                NSApp.terminate(nil)
            }
        }
        return true
    }

    /// An older install still running from /Applications must quit before
    /// its bundle is replaced, and so only one Zz stays in the menu bar.
    private func quitOtherInstances() {
        guard let bundleID = Bundle.main.bundleIdentifier else { return }
        let others = NSRunningApplication.runningApplications(withBundleIdentifier: bundleID)
            .filter { $0 != NSRunningApplication.current }
        others.forEach { $0.terminate() }
        let deadline = Date().addingTimeInterval(5)
        while others.contains(where: { !$0.isTerminated }) && Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        }
        others.filter { !$0.isTerminated }.forEach { $0.forceTerminate() }
    }

    /// Copies next to the destination first so a failed copy never leaves
    /// the user without an installed app.
    private func installCopy(of source: URL, at destination: URL) throws {
        let fileManager = FileManager.default
        let staging = destination.deletingLastPathComponent()
            .appendingPathComponent(".\(destination.lastPathComponent).moving")
        try? fileManager.removeItem(at: staging)
        // Without the quarantine flag the copy isn't translocated again.
        try runTool("/usr/bin/ditto", ["--noqtn", source.path, staging.path])
        if fileManager.fileExists(atPath: destination.path) {
            _ = try fileManager.replaceItemAt(destination, withItemAt: staging)
        } else {
            try fileManager.moveItem(at: staging, to: destination)
        }
    }

    private func runTool(_ path: String, _ arguments: [String]) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: path)
        process.arguments = arguments
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        try process.run()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            throw NSError(
                domain: "AgentsSleepPreventer",
                code: Int(process.terminationStatus),
                userInfo: [
                    NSLocalizedDescriptionKey:
                        "\(process.executableURL?.lastPathComponent ?? path) failed (exit \(process.terminationStatus))"
                ]
            )
        }
    }

    private func showAlert(_ title: String, _ message: String) {
        NSApp.activate(ignoringOtherApps: true)
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = message
        alert.runModal()
    }

    // MARK: - Permissions panel
    //
    // ASP needs exactly two TCC permissions, both for dictation:
    // Accessibility (hotkey event tap + text insertion) and Microphone.
    // The panel shows what's missing, deep-links to the right System
    // Settings pane, and re-checks live; once Accessibility appears the
    // agent is restarted so the hotkey listener actually starts. It is the
    // only permissions UI: the agent's first-launch onboarding only offers
    // the dictation model.

    private func accessibilityGranted() -> Bool {
        AXIsProcessTrusted()
    }

    private func allPermissionsGranted() -> Bool {
        accessibilityGranted()
            && AVCaptureDevice.authorizationStatus(for: .audio) == .authorized
    }

    @objc private func showPermissionsPanelAction() {
        popover.performClose(nil)
        showPermissionsPanel()
    }

    private func showPermissionsPanel() {
        if permissionsWindow == nil {
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 430, height: 190),
                styleMask: [.titled, .closable],
                backing: .buffered,
                defer: false
            )
            window.title = "ASP Permissions"
            window.isReleasedWhenClosed = false
            window.center()
            permissionsWindow = window
        }
        lastAccessibilityGranted = accessibilityGranted()
        renderPermissions()

        permissionsTimer?.invalidate()
        let timer = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in
            self?.permissionsTick()
        }
        RunLoop.main.add(timer, forMode: .common)
        permissionsTimer = timer

        NSApp.activate(ignoringOtherApps: true)
        permissionsWindow?.makeKeyAndOrderFront(nil)
    }

    private func permissionsTick() {
        guard let window = permissionsWindow, window.isVisible else {
            permissionsTimer?.invalidate()
            permissionsTimer = nil
            return
        }
        let granted = accessibilityGranted()
        if granted && !lastAccessibilityGranted && !isPreview {
            // The hotkey listener only starts at agent launch; pick the
            // fresh grant up immediately.
            stopAgent()
            startAgent()
        }
        lastAccessibilityGranted = granted
        renderPermissions()
    }

    private func renderPermissions() {
        guard let window = permissionsWindow else { return }

        let micStatus = AVCaptureDevice.authorizationStatus(for: .audio)
        let micRow: NSView
        switch micStatus {
        case .authorized:
            micRow = permissionRow(
                name: "Microphone",
                caption: "Voice recording for dictation",
                granted: true, actionTitle: "", action: nil)
        case .notDetermined:
            micRow = permissionRow(
                name: "Microphone",
                caption: "Voice recording for dictation",
                granted: false, actionTitle: "Allow…",
                action: #selector(requestMicAccess))
        default:
            micRow = permissionRow(
                name: "Microphone",
                caption: "Voice recording for dictation",
                granted: false, actionTitle: "Open Settings…",
                action: #selector(openMicSettings))
        }

        let accessibilityOK = accessibilityGranted()
        var accessibilityViews: [NSView] = [
            permissionRow(
                name: "Accessibility",
                caption: "Dictation hotkey and text insertion",
                granted: accessibilityOK,
                actionTitle: "Open Settings…",
                action: #selector(openAccessibilitySettings)),
        ]
        if !accessibilityOK {
            let reset = NSButton(
                title: "Switch already on but still red? Reset it…",
                target: self,
                action: #selector(resetAccessibilityPermission)
            )
            reset.isBordered = false
            reset.contentTintColor = .linkColor
            reset.font = NSFont.systemFont(ofSize: 11)
            accessibilityViews.append(reset)
        }
        let accessibility = NSStackView(views: accessibilityViews)
        accessibility.orientation = .vertical
        accessibility.alignment = .leading
        accessibility.spacing = 4
        // Keeps "Open Settings…" aligned with the microphone row's action.
        accessibilityViews[0].widthAnchor
            .constraint(equalTo: accessibility.widthAnchor).isActive = true

        let intro = label(
            "Dictation runs entirely on this Mac. It needs these two permissions:",
            size: 12,
            color: .secondaryLabelColor
        )
        intro.lineBreakMode = .byWordWrapping
        intro.maximumNumberOfLines = 2
        intro.preferredMaxLayoutWidth = 390

        let stack = NSStackView(views: [
            intro,
            accessibility,
            micRow,
            {
                let note = label(
                    allPermissionsGranted()
                        ? "Everything is in place."
                        : "Statuses refresh automatically once granted.",
                    size: 11,
                    color: .secondaryLabelColor
                )
                return note
            }(),
        ])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 16
        stack.edgeInsets = NSEdgeInsets(top: 20, left: 20, bottom: 16, right: 20)
        stack.translatesAutoresizingMaskIntoConstraints = false

        let container = NSView()
        container.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: container.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: container.trailingAnchor),
            stack.topAnchor.constraint(equalTo: container.topAnchor),
        ])
        window.contentView = container
        for row in stack.arrangedSubviews where row is NSStackView {
            row.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -40).isActive = true
        }
        // The reset link comes and goes with the Accessibility status.
        window.setContentSize(NSSize(width: 430, height: stack.fittingSize.height))
    }

    private func permissionRow(
        name: String,
        caption: String,
        granted: Bool,
        actionTitle: String,
        action: Selector?
    ) -> NSView {
        let dot = label("●", size: 13, color: granted ? .systemGreen : .systemRed)

        let title = label(name, size: 13, weight: .semibold, color: .labelColor)
        let detail = label(caption, size: 11, color: .secondaryLabelColor)
        let text = NSStackView(views: [title, detail])
        text.orientation = .vertical
        text.alignment = .leading
        text.spacing = 2
        text.setContentHuggingPriority(.defaultLow, for: .horizontal)

        let row = NSStackView(views: [dot, text])
        row.orientation = .horizontal
        row.alignment = .centerY
        row.spacing = 10

        if granted {
            row.addArrangedSubview(label("Granted", size: 11, color: .systemGreen))
        } else if let action {
            let button = NSButton(title: actionTitle, target: self, action: action)
            button.bezelStyle = .rounded
            button.controlSize = .small
            row.addArrangedSubview(button)
        }
        return row
    }

    /// Reuses the popover's label style for the permissions panel.
    private func label(
        _ text: String,
        size: CGFloat,
        weight: NSFont.Weight = .regular,
        color: NSColor
    ) -> NSTextField {
        let field = NSTextField(labelWithString: text)
        field.font = NSFont.systemFont(ofSize: size, weight: weight)
        field.textColor = color
        field.lineBreakMode = .byTruncatingTail
        field.maximumNumberOfLines = 1
        return field
    }

    /// A grant recorded for another copy or an older signature of the app
    /// keeps the switch on in System Settings while AXIsProcessTrusted()
    /// stays false. Dropping the entry and prompting again registers this
    /// copy; the user then flips the fresh switch.
    @objc private func resetAccessibilityPermission() {
        if let bundleID = Bundle.main.bundleIdentifier {
            do {
                try runTool("/usr/bin/tccutil", ["reset", "Accessibility", bundleID])
            } catch {
                NSLog("Failed to reset Accessibility permission: \(error)")
            }
        }
        openAccessibilitySettings()
    }

    @objc private func openAccessibilitySettings() {
        // Prompts (once per app) and auto-adds ASP to the Accessibility list
        let options =
            [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        AXIsProcessTrustedWithOptions(options)
        if let url = URL(
            string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        ) {
            NSWorkspace.shared.open(url)
        }
    }

    @objc private func requestMicAccess() {
        AVCaptureDevice.requestAccess(for: .audio) { _ in
            DispatchQueue.main.async {
                self.renderPermissions()
            }
        }
    }

    @objc private func openMicSettings() {
        if let url = URL(
            string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        ) {
            NSWorkspace.shared.open(url)
        }
    }

    private func isHooksInstalled() -> Bool {
        let home = FileManager.default.homeDirectoryForCurrentUser
        let claudeHooksPath = home
            .appendingPathComponent(".claude/hooks/prevent-sleep.sh")
        let hasClaudeHooks = FileManager.default.fileExists(atPath: claudeHooksPath.path)
            && claudeSubagentHookInstalled(home)

        let codexHooksPath = home.appendingPathComponent(".codex/hooks.json")
        guard
            let hooksData = try? Data(contentsOf: codexHooksPath),
            let hooksText = String(data: hooksData, encoding: .utf8)
        else {
            return false
        }

        let hasCodexHooks = hooksText.contains("AgentsSleepPreventer.app/Contents/MacOS/asp")
            || hooksText.contains("/usr/local/bin/asp")
            || hooksText.contains("/usr/local/bin/agents-sleep-preventer")
        return hasClaudeHooks && hasCodexHooks
    }

    /// Mirrors the CLI's is_claude_hooks_installed: upgrades from
    /// pre-subagent versions must re-run setup to pick up the
    /// SubagentStart/SubagentStop/PostToolUse keep-awake hooks.
    private func claudeSubagentHookInstalled(_ home: URL) -> Bool {
        let settingsPath = home.appendingPathComponent(".claude/settings.json")
        guard let data = try? Data(contentsOf: settingsPath) else {
            return false // missing file: setup can create it
        }
        guard let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            // Unparseable settings.json: `asp install` would fail on the same
            // parse, so prompting setup could never succeed. Fail open like
            // the CLI and run with the existing script-based hooks.
            return true
        }
        guard
            let hooks = json["hooks"] as? [String: Any],
            let groups = hooks["SubagentStop"],
            let groupsData = try? JSONSerialization.data(withJSONObject: groups),
            let groupsText = String(data: groupsData, encoding: .utf8)
        else {
            return false
        }
        return groupsText.contains("refresh-sleep.sh")
    }

    private func promptInstallHooksIfNeeded() {
        if isHooksInstalled() {
            return
        }
        showInstallDialog(canCancel: false)
    }

    private func showInstallDialog(canCancel: Bool = true) {
        let alert = NSAlert()
        alert.messageText = "Install Agent Hooks"
        alert.informativeText = """
            This will configure Claude Code and Codex hooks to automatically prevent sleep while agents are working.

            The hooks will:
            • Prevent system sleep when an agent starts a task
            • Re-enable sleep when the agent finishes

            Administrator password required.
            """
        alert.addButton(withTitle: "Install Hooks")
        if canCancel {
            alert.addButton(withTitle: "Cancel")
        }

        let contentView = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 30))
        let debugCheck = NSButton(checkboxWithTitle: "Enable debug logging", target: nil, action: nil)
        debugCheck.state = .off
        debugCheck.frame = NSRect(x: 0, y: 5, width: 300, height: 20)
        contentView.addSubview(debugCheck)
        alert.accessoryView = contentView

        let response = alert.runModal()
        if response == .alertFirstButtonReturn {
            installHooks(debug: debugCheck.state == .on)
        }
    }

    private func installHooks(debug: Bool = false) {
        if isInstalling {
            return
        }
        isInstalling = true

        // TODO: Use debug flag when implemented in CLI
        _ = debug

        let cliPath = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")
            .path
        let realUser = NSUserName()
        let command = "SUDO_USER=\(realUser) \(cliPath) install -y"
        let applescript = "do shell script \"\(escapeForAppleScript(command))\" with administrator privileges"

        DispatchQueue.global(qos: .userInitiated).async {
            let process = Process()
            process.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
            process.arguments = ["-e", applescript]
            let errPipe = Pipe()
            process.standardError = errPipe

            do {
                try process.run()
            } catch {
                DispatchQueue.main.async {
                    self.isInstalling = false
                    self.showInstallError("Failed to start installer: \(error)")
                }
                return
            }

            let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            let errText = String(data: errData, encoding: .utf8) ?? ""
            let status = process.terminationStatus

            DispatchQueue.main.async {
                self.isInstalling = false
                if status == 0 {
                    self.showInstallSuccess()
                    self.refreshMenu()
                    return
                }
                if errText.contains("-128") || errText.contains("User canceled") {
                    return
                }
                self.showInstallError(errText.isEmpty ? "Install failed." : errText)
            }
        }
    }

    private func showInstallSuccess() {
        let alert = NSAlert()
        alert.messageText = "Setup complete"
        alert.informativeText = "Restart Claude Code or Codex to activate sleep prevention."
        alert.addButton(withTitle: "OK")
        alert.runModal()
    }

    private func showInstallError(_ message: String) {
        let alert = NSAlert()
        alert.messageText = "Setup failed"
        alert.informativeText = message
        alert.addButton(withTitle: "OK")
        alert.runModal()
    }

    private func escapeForAppleScript(_ text: String) -> String {
        return text
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
    }

    private func showUninstallDialog() {
        let alert = NSAlert()
        alert.messageText = "Uninstall Agent Session Pilot"
        alert.informativeText = "Select what to remove:"
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Uninstall")
        alert.addButton(withTitle: "Cancel")

        let contentView = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 100))

        let hooksCheck = NSButton(checkboxWithTitle: "Remove agent hooks", target: nil, action: nil)
        hooksCheck.state = .on
        hooksCheck.frame = NSRect(x: 0, y: 70, width: 300, height: 20)

        let modelCheck = NSButton(checkboxWithTitle: "Remove Whisper model (~1.5 GB)", target: nil, action: nil)
        modelCheck.state = .on
        modelCheck.frame = NSRect(x: 0, y: 45, width: 300, height: 20)

        let dataCheck = NSButton(checkboxWithTitle: "Remove app data and logs", target: nil, action: nil)
        dataCheck.state = .on
        dataCheck.frame = NSRect(x: 0, y: 20, width: 300, height: 20)

        contentView.addSubview(hooksCheck)
        contentView.addSubview(modelCheck)
        contentView.addSubview(dataCheck)
        alert.accessoryView = contentView

        let response = alert.runModal()
        if response == .alertFirstButtonReturn {
            performUninstall(
                removeHooks: hooksCheck.state == .on,
                removeModel: modelCheck.state == .on,
                removeData: dataCheck.state == .on
            )
        }
    }

    private func performUninstall(removeHooks: Bool, removeModel: Bool, removeData: Bool) {
        if isUninstalling {
            return
        }
        isUninstalling = true

        var args = ["uninstall"]
        if !removeModel {
            args.append("-k")
        }
        if !removeHooks {
            args.append("--keep-hooks")
        }
        if !removeData {
            args.append("--keep-data")
        }

        let cliPath = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/asp")
            .path
        let realUser = NSUserName()
        let command = (["SUDO_USER=\(realUser)", cliPath] + args).joined(separator: " ")
        let applescript = "do shell script \"\(escapeForAppleScript(command))\" with administrator privileges"

        DispatchQueue.global(qos: .userInitiated).async {
            let process = Process()
            process.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
            process.arguments = ["-e", applescript]
            let errPipe = Pipe()
            process.standardError = errPipe

            do {
                try process.run()
            } catch {
                DispatchQueue.main.async {
                    self.isUninstalling = false
                    self.showUninstallError("Failed to start uninstaller: \(error)")
                }
                return
            }

            let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            let errText = String(data: errData, encoding: .utf8) ?? ""
            let status = process.terminationStatus

            DispatchQueue.main.async {
                self.isUninstalling = false
                if status == 0 {
                    self.showUninstallSuccess()
                    NSApp.terminate(nil)
                    return
                }
                if errText.contains("-128") || errText.contains("User canceled") {
                    return
                }
                self.showUninstallError(errText.isEmpty ? "Uninstall failed." : errText)
            }
        }
    }

    private func showUninstallSuccess() {
        let alert = NSAlert()
        alert.messageText = "Uninstall complete"
        alert.informativeText = "Agent Session Pilot has been removed."
        alert.addButton(withTitle: "OK")
        alert.runModal()
    }

    private func showUninstallError(_ message: String) {
        let alert = NSAlert()
        alert.messageText = "Uninstall failed"
        alert.informativeText = message
        alert.addButton(withTitle: "OK")
        alert.runModal()
    }
}

extension AppDelegate: NSPopoverDelegate {
    func popoverDidClose(_ notification: Notification) {
        updateStatusVisibility()
    }
}

/// Sparkle's own windows, except while `asp update` installs: each question
/// then gets "install" and nothing is shown.
final class UpdateDriver: NSObject, SPUUserDriver, SPUUpdaterDelegate {
    private let windows: SPUStandardUserDriver
    /// Answers Sparkle's open question, such as an update found by a
    /// background check and waiting behind the popover's badge.
    private var answer: ((SPUUserUpdateChoice) -> Void)?
    /// Set while installing without windows; told why it failed.
    private var onFailure: ((String) -> Void)?

    init(windowsDelegate: SPUStandardUserDriverDelegate) {
        windows = SPUStandardUserDriver(hostBundle: .main, delegate: windowsDelegate)
    }

    func installWithoutWindows(_ updater: SPUUpdater, onFailure: @escaping (String) -> Void) {
        self.onFailure = onFailure
        guard updater.sessionInProgress else {
            updater.checkForUpdates()
            return
        }
        let answer = self.answer
        windows.dismissUpdateInstallation()
        answer?(.install)
    }

    private func fail(_ error: Error) {
        onFailure?(error.localizedDescription)
        onFailure = nil
    }

    /// Asks the user, or answers for them. Sparkle takes one answer only,
    /// and the windows keep theirs after `installWithoutWindows` gave it.
    private func ask(
        _ reply: @escaping (SPUUserUpdateChoice) -> Void,
        inWindow show: (@escaping (SPUUserUpdateChoice) -> Void) -> Void
    ) {
        guard onFailure == nil else {
            reply(.install)
            return
        }
        var answered = false
        let once: (SPUUserUpdateChoice) -> Void = { [weak self] choice in
            guard !answered else { return }
            answered = true
            self?.answer = nil
            reply(choice)
        }
        answer = once
        show(once)
    }

    func updater(
        _ updater: SPUUpdater,
        didFinishUpdateCycleFor updateCheck: SPUUpdateCheck,
        error: Error?
    ) {
        if let error { fail(error) }
    }

    func show(
        _ request: SPUUpdatePermissionRequest,
        reply: @escaping (SUUpdatePermissionResponse) -> Void
    ) {
        windows.show(request, reply: reply)
    }

    func showUserInitiatedUpdateCheck(cancellation: @escaping () -> Void) {
        if onFailure == nil { windows.showUserInitiatedUpdateCheck(cancellation: cancellation) }
    }

    func showUpdateFound(
        with appcastItem: SUAppcastItem,
        state: SPUUserUpdateState,
        reply: @escaping (SPUUserUpdateChoice) -> Void
    ) {
        ask(reply) { windows.showUpdateFound(with: appcastItem, state: state, reply: $0) }
    }

    func showUpdateReleaseNotes(with downloadData: SPUDownloadData) {
        if onFailure == nil { windows.showUpdateReleaseNotes(with: downloadData) }
    }

    func showUpdateReleaseNotesFailedToDownloadWithError(_ error: Error) {
        if onFailure == nil { windows.showUpdateReleaseNotesFailedToDownloadWithError(error) }
    }

    func showUpdateNotFoundWithError(_ error: Error, acknowledgement: @escaping () -> Void) {
        guard onFailure != nil else {
            windows.showUpdateNotFoundWithError(error, acknowledgement: acknowledgement)
            return
        }
        fail(error)
        acknowledgement()
    }

    func showUpdaterError(_ error: Error, acknowledgement: @escaping () -> Void) {
        guard onFailure != nil else {
            windows.showUpdaterError(error, acknowledgement: acknowledgement)
            return
        }
        fail(error)
        acknowledgement()
    }

    func showDownloadInitiated(cancellation: @escaping () -> Void) {
        if onFailure == nil { windows.showDownloadInitiated(cancellation: cancellation) }
    }

    func showDownloadDidReceiveExpectedContentLength(_ expectedContentLength: UInt64) {
        if onFailure == nil {
            windows.showDownloadDidReceiveExpectedContentLength(expectedContentLength)
        }
    }

    func showDownloadDidReceiveData(ofLength length: UInt64) {
        if onFailure == nil { windows.showDownloadDidReceiveData(ofLength: length) }
    }

    func showDownloadDidStartExtractingUpdate() {
        if onFailure == nil { windows.showDownloadDidStartExtractingUpdate() }
    }

    func showExtractionReceivedProgress(_ progress: Double) {
        if onFailure == nil { windows.showExtractionReceivedProgress(progress) }
    }

    func showReady(toInstallAndRelaunch reply: @escaping (SPUUserUpdateChoice) -> Void) {
        ask(reply) { windows.showReady(toInstallAndRelaunch: $0) }
    }

    func showInstallingUpdate(
        withApplicationTerminated applicationTerminated: Bool,
        retryTerminatingApplication: @escaping () -> Void
    ) {
        if onFailure == nil {
            windows.showInstallingUpdate(
                withApplicationTerminated: applicationTerminated,
                retryTerminatingApplication: retryTerminatingApplication)
        }
    }

    func showUpdateInstalledAndRelaunched(
        _ relaunched: Bool,
        acknowledgement: @escaping () -> Void
    ) {
        windows.showUpdateInstalledAndRelaunched(relaunched, acknowledgement: acknowledgement)
    }

    func showUpdateInFocus() {
        windows.showUpdateInFocus()
    }

    func dismissUpdateInstallation() {
        answer = nil
        windows.dismissUpdateInstallation()
    }
}

/// Two things here:
/// 1. Sparkle shows its UI only once the feed check returns, well after the
///    menu click. Without activating at that moment an accessory app's
///    update window opens behind every other app, so the click appears to
///    do nothing.
/// 2. Gentle reminders: a background check must not steal focus with a
///    window. We handle it ourselves by showing an update badge in the
///    popover; clicking it brings Sparkle's update alert in focus.
extension AppDelegate: SPUStandardUserDriverDelegate {
    var supportsGentleScheduledUpdateReminders: Bool { true }

    func standardUserDriverShouldHandleShowingScheduledUpdate(
        _ update: SUAppcastItem,
        andInImmediateFocus immediateFocus: Bool
    ) -> Bool {
        // We show the badge instead; the user opens the alert when ready.
        false
    }

    func standardUserDriverWillHandleShowingUpdate(
        _ handleShowingUpdate: Bool,
        forUpdate update: SUAppcastItem,
        state: SPUUserUpdateState
    ) {
        if handleShowingUpdate {
            NSApp.activate(ignoringOtherApps: true)
        } else {
            // Ours to show: badge the popover, no focus stealing.
            setUpdateAvailable(true)
        }
    }

    func standardUserDriverWillShowModalAlert() {
        NSApp.activate(ignoringOtherApps: true)
    }

    func standardUserDriverWillFinishUpdateSession() {
        setUpdateAvailable(false)
    }
}

@main
struct ASPMenubarApp {
    static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        app.delegate = delegate
        app.run()
    }
}
