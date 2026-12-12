import QtQuick
import QtQuick.Controls as Controls
import Quickshell
import Quickshell.Io
import qs.Commons as Commons
import qs.Ui as Ui

Ui.BarWidget {
    id: host
    moduleName: "jobfinder.scan"
    readonly property string runtimeDir: Quickshell.env("XDG_RUNTIME_DIR")
    readonly property bool unloadOnExit: setting("unloadOnExit", true) === true && runtimeDir !== ""
    property bool appRunning: false
    visible: activity.active
    implicitWidth: activity.item ? activity.item.implicitWidth : 0
    implicitHeight: activity.item ? activity.item.implicitHeight : 0

    function close() {
        if (activity.item) activity.item.close()
    }

    Loader {
        id: activity
        anchors.fill: parent
        active: !host.unloadOnExit || host.appRunning
        sourceComponent: Activity {
            bar: host.bar
            settings: host.settings
            fixedEdge: host.fixedEdge
            inTraySection: host.inTraySection
            underFullscreen: host.underFullscreen
        }
    }

    // Interactive app sessions and active schedule runs hold shared locks.
    // The exclusive probe conflicts until the last one ends.
    Process {
        id: sessionProbe
        command: ["flock", "--nonblock", "--no-fork", "--conflict-exit-code", "42",
                  host.runtimeDir + "/jobfinder-widget.lock", "true"]
        onExited: (code, status) => {
            if (status === 0 && (code === 0 || code === 42))
                host.appRunning = code === 42
        }
    }

    Timer {
        running: host.unloadOnExit
        triggeredOnStart: true
        repeat: true
        interval: 2000
        onTriggered: sessionProbe.running = true
    }

    component Activity: Ui.BarWidget {
        id: root
        moduleName: "jobfinder.scan"
        property var snapshot: null
        property var desktopTasks: null
        property var shortlist: null
        property var notifications: null
        property bool shortlistLoaded: false
        property bool tasksLoaded: false
        property bool notificationsLoaded: false
        property bool startingManualScan: false
        property var pendingNotificationArgs: null
        property var pendingShortlistArgs: null
        property var lastRejectedJob: null
        property real tasksTime: 0
        readonly property var taskRows: desktopTasks ? desktopTasks.tasks : []
        readonly property int unreadCount: notifications && typeof notifications.unread === "number"
            ? Math.max(0, notifications.unread) : 0
        readonly property var notificationItems: notifications && Array.isArray(notifications.items)
            ? notifications.items : []
        readonly property bool hasUrgentUnread: notificationItems.some(item => item && !item.read && item.kind === "scan_failed")
        readonly property string unreadBadgeText: unreadCount > 99
            ? strings.t("unreadOverflow") : Commons.I18n.formatNumber(unreadCount)
        property bool unavailable: false
        readonly property string origin: snapshot ? (snapshot.origin || "") : ""
        readonly property string title: unavailable ? strings.t("unavailable")
            : origin === "manual" ? strings.t("manual")
            : origin === "scheduled" ? strings.t("scheduled")
            : snapshot && snapshot.snoozed_until ? strings.t("snoozed") : "JobFinder"
        readonly property var activity: snapshot ? snapshot.activity : null
        readonly property bool activeScan: origin !== ""
        readonly property bool stopping: !!(snapshot && snapshot.stopping)
        readonly property bool paused: !!(snapshot && snapshot.paused)
        readonly property bool waiting: !!(activity && activity.waiting_for_game)
        readonly property var progress: !activity || activity.phase === "checking_open" ? null
            : activity.posts && activity.posts.total > 0 ? activity.posts
            : activity.searches && activity.searches.total > 0 ? activity.searches : null
        readonly property string phaseText: stopping ? strings.t("stopping")
            : paused ? strings.t("paused")
            : waiting ? strings.t("waiting")
            : activity ? strings.t("phase." + activity.phase) : strings.t("legacyRunning")
        readonly property string statusText: (root.activeScan && (root.stopping || root.paused || root.waiting)
            ? root.phaseText : root.title)
            + (root.progress ? " · " + root.progressText("compactProgress", root.progress) : "")
        readonly property string barLabelText: root.bar && root.bar.vertical ? ""
            : root.activeScan ? root.statusText
            : !root.unavailable && root.unreadCount > 0 ? root.unreadBadgeText : ""
        readonly property string barTooltipText: !root.unavailable && root.unreadCount > 0
            ? root.statusText + " · " + strings.tn("unreadTooltip", root.unreadCount).arg(Commons.I18n.formatNumber(root.unreadCount))
            : root.statusText
        property string failedAction: ""
        readonly property var clockLocale: Qt.locale(Commons.I18n.formatLocale)
        property bool detailsOpen: false
        implicitWidth: button.implicitWidth
        implicitHeight: button.implicitHeight

        onActiveScanChanged: {
            if (activeScan) {
                startingManualScan = false
                manualScanTimer.stop()
            }
            pollNotifications()
        }

        function close() {
            detailsOpen = false
            lastRejectedJob = null
        }

        function timeAt(timestamp) {
            return new Date(timestamp * 1000).toLocaleTimeString(clockLocale, Locale.ShortFormat)
        }

        function notificationTime(timestamp) {
            if (!timestamp) return ""
            const date = new Date(timestamp * 1000)
            const now = new Date()
            const sameDay = date.getFullYear() === now.getFullYear()
                && date.getMonth() === now.getMonth()
                && date.getDate() === now.getDate()
            const clock = date.toLocaleTimeString(clockLocale, Locale.ShortFormat)
            return sameDay ? clock : date.toLocaleDateString(clockLocale, Locale.ShortFormat) + " · " + clock
        }

        function notificationDotColor(kind) {
            switch (kind) {
            case "scan_failed": return Commons.Color.urgent
            case "good_match":
            case "scan_finished":
            case "follow_up":
            case "company_changed":
            case "application_reply":
                return Commons.Color.accent
            default:
                return Qt.alpha(Commons.Color.popups.text, 0.5)
            }
        }

        Commons.Translations {
            id: strings
            directory: Qt.resolvedUrl("i18n")
        }

        function command(action, extraArgs) {
            const defaults = installDefaults()
            const args = [setting("executable", defaults.executable || "jobfinder"), action]
            if (extraArgs && extraArgs.length) {
                for (let i = 0; i < extraArgs.length; i++) args.push(extraArgs[i])
            }
            if (action === "task-manager" || action === "live-tasks" || action === "open") {
                const port = setting("port", defaults.port || 0)
                if (port) args.push("--port", String(port))
            }
            if (defaults.extractAppImage && args[0] === defaults.executable)
                args.unshift("env", "APPIMAGE_EXTRACT_AND_RUN=1")
            const db = setting("database", defaults.database || "")
            if (db) args.push("--database", db)
            return args
        }

        function run(action) {
            if (request.running) return
            request.action = action
            request.command = command(action)
            request.running = true
        }

        function launch(action, extraArgs) {
            Quickshell.execDetached(command(action, extraArgs))
            if (action === "task-manager" || action === "open") close()
        }

        function startManualScan() {
            if (root.activeScan || root.startingManualScan) return
            root.failedAction = ""
            root.startingManualScan = true
            manualScanTimer.restart()
            Quickshell.execDetached(command("scan", ["--manual"]))
        }

        function runNotificationCommand(action, extraArgs) {
            const cmd = command(action, extraArgs)
            if (notificationRequest.running) {
                if (action === "widget-notifications-read") {
                    pendingNotificationArgs = { action: action, extraArgs: extraArgs || [] }
                }
                return
            }
            notificationRequest.command = cmd
            notificationRequest.running = true
        }

        function pollNotifications() {
            runNotificationCommand("widget-notifications")
        }

        function markOneNotificationRead(id) {
            if (!id) return
            runNotificationCommand("widget-notifications-read", ["--id", String(id)])
        }

        function markAllNotificationsRead() {
            let maxId = 0
            for (let i = 0; i < notificationItems.length; i++) {
                const item = notificationItems[i]
                if (item && item.id > maxId) maxId = item.id
            }
            if (maxId > 0) {
                runNotificationCommand("widget-notifications-read", ["--up-to", String(maxId)])
            } else {
                runNotificationCommand("widget-notifications-read")
            }
        }

        function openNotification(item) {
            if (!item) return
            if (!item.read && item.id) markOneNotificationRead(item.id)
            if (item.link) launch("open", [item.link])
        }

        function runShortlistCommand(action, extraArgs, rejectedJob) {
            if (shortlistRequest.running) {
                if (action === "widget-match-reject") {
                    pendingShortlistArgs = { action: action, extraArgs: extraArgs || [], rejectedJob: rejectedJob }
                }
                return
            }
            shortlistRequest.action = action
            shortlistRequest.pendingRejectedJob = rejectedJob !== undefined ? rejectedJob : undefined
            shortlistRequest.command = command(action, extraArgs)
            shortlistRequest.running = true
        }

        function pollShortlist() {
            runShortlistCommand("widget-shortlist")
        }

        function rejectShortlistJob(job) {
            if (!job || !job.id) return
            root.failedAction = ""
            runShortlistCommand("widget-match-reject", ["--id", String(job.id)], {
                id: job.id,
                title: job.title || strings.t("untitledJob")
            })
        }

        function undoRejectShortlistJob() {
            if (!root.lastRejectedJob || !root.lastRejectedJob.id) return
            root.failedAction = ""
            runShortlistCommand("widget-match-reject", ["--id", String(root.lastRejectedJob.id), "--undo"], null)
        }

        function progressText(key, progress) {
            return strings.t(key)
                .arg(Commons.I18n.formatNumber(progress.completed))
                .arg(Commons.I18n.formatNumber(progress.total))
        }

        function providerName(provider) {
            switch (provider) {
            case "openai": return "OpenAI"
            case "anthropic": return "Anthropic"
            case "llama_cpp": return strings.t("jobfinderModel")
            case "local": return strings.t("localServer")
            default: return provider
            }
        }

        function installDefaults() {
            try {
                return JSON.parse(installation.text()) || {}
            } catch (e) {
                return {}
            }
        }

        function pollTasks() {
            if (taskRequest.running) return
            taskRequest.command = command("live-tasks")
            taskRequest.running = true
        }

        function taskMeta(task) {
            const parts = []
            if (task.stopping) parts.push(strings.t("taskStopping"))
            else if (task.paused) parts.push(strings.t("taskPaused"))
            if (task.started_at) {
                const seconds = Math.max(0, Math.floor(tasksTime / 1000 - task.started_at))
                const hours = Math.floor(seconds / 3600)
                const minutes = Math.floor(seconds / 60) % 60
                parts.push((hours ? hours + ":" + String(minutes).padStart(2, "0") : String(minutes))
                    + ":" + String(seconds % 60).padStart(2, "0"))
            }
            return parts.join(" · ")
        }

        Process {
            id: taskRequest
            stdout: StdioCollector { id: taskResponse; waitForEnd: true }
            onExited: code => {
                try {
                    const payload = code === 0 ? JSON.parse(taskResponse.text) : null
                    root.desktopTasks = payload && Array.isArray(payload.tasks) ? payload : null
                } catch (e) {
                    root.desktopTasks = null
                }
                root.tasksTime = Date.now()
                root.tasksLoaded = true
            }
        }

        Timer {
            interval: 2000
            running: root.detailsOpen
            repeat: true
            triggeredOnStart: true
            onTriggered: root.pollTasks()
        }

        Process {
            id: shortlistRequest
            property string action: "widget-shortlist"
            property var pendingRejectedJob: undefined
            stdout: StdioCollector { id: shortlistResponse; waitForEnd: true }
            onExited: code => {
                try {
                    if (code !== 0) throw Error()
                    const rows = JSON.parse(shortlistResponse.text)
                    root.shortlist = Array.isArray(rows) ? rows : null
                    if (action === "widget-match-reject") {
                        root.failedAction = ""
                        if (pendingRejectedJob !== undefined) root.lastRejectedJob = pendingRejectedJob
                    }
                } catch (e) {
                    if (action === "widget-shortlist") {
                        root.shortlist = null
                    } else {
                        root.failedAction = strings.t("actionFailed")
                    }
                }
                pendingRejectedJob = undefined
                root.shortlistLoaded = true
                if (root.pendingShortlistArgs) {
                    const next = root.pendingShortlistArgs
                    root.pendingShortlistArgs = null
                    root.runShortlistCommand(next.action, next.extraArgs, next.rejectedJob)
                }
            }
        }

        Timer {
            interval: 10000
            running: root.detailsOpen
            repeat: true
            triggeredOnStart: true
            onTriggered: root.pollShortlist()
        }

        FileView {
            id: installation
            path: Qt.resolvedUrl("install.json")
            blockLoading: true
            printErrors: false
        }
        Process {
            id: request
            property string action: "scan-status"
            stdout: StdioCollector { id: response; waitForEnd: true }
            onExited: (code, status) => {
                try {
                    if (code !== 0) throw Error()
                    root.snapshot = JSON.parse(response.text)
                    root.unavailable = false
                    if (action !== "scan-status") root.failedAction = ""
                } catch (e) {
                    if (action === "scan-status") {
                        root.snapshot = null
                        root.unavailable = true
                    } else {
                        root.failedAction = strings.t("actionFailed")
                        root.run("scan-status")
                    }
                }
            }
        }
        Process {
            id: notificationRequest
            stdout: StdioCollector { id: notificationResponse; waitForEnd: true }
            onExited: code => {
                try {
                    const payload = code === 0 ? JSON.parse(notificationResponse.text) : null
                    root.notifications = payload && Array.isArray(payload.items) ? payload : null
                } catch (e) {
                    root.notifications = null
                }
                root.notificationsLoaded = true
                if (root.pendingNotificationArgs) {
                    const next = root.pendingNotificationArgs
                    root.pendingNotificationArgs = null
                    root.runNotificationCommand(next.action, next.extraArgs)
                }
            }
        }

        Timer {
            interval: root.detailsOpen || root.activeScan ? 5000 : 15000
            running: true
            repeat: true
            triggeredOnStart: true
            onTriggered: root.pollNotifications()
        }

        Timer {
            id: manualScanTimer
            interval: 6000
            repeat: false
            onTriggered: {
                root.startingManualScan = false
                root.pollNotifications()
            }
        }

        Timer {
            interval: root.startingManualScan ? 500 : (root.activeScan || root.detailsOpen ? 2000 : 10000)
            running: true
            repeat: true
            triggeredOnStart: true
            onTriggered: root.run("scan-status")
        }
        Ui.BarIconButton {
            id: button
            anchors.fill: parent
            bar: root.bar
            labelText: root.barLabelText
            tooltipText: root.barTooltipText
            active: root.unavailable
            dimmed: !root.activeScan && root.unreadCount === 0 && !!(root.snapshot && root.snapshot.snoozed_until)
            pressFeedbackButtons: Qt.LeftButton
            iconComponent: Component {
                JobFinderIcon {
                    iconSize: button.opticalSize
                    color: button.active && button.useActiveColor ? button.activeColor : button.foreground
                    sparkColor: root.activeScan && !root.paused && !root.waiting && !root.stopping
                        ? Commons.Color.accent
                        : !root.unavailable && root.hasUrgentUnread ? Commons.Color.urgent
                        : !root.unavailable && root.unreadCount > 0 ? Commons.Color.accent : color
                }
            }
            onPressed: function(mouseButton) {
                if (mouseButton !== Qt.LeftButton) return
                root.detailsOpen = !root.detailsOpen
                if (root.detailsOpen) {
                    root.run("scan-status")
                    root.pollNotifications()
                }
            }
        }
        Ui.PopupCard {
            id: details
            anchorItem: root
            bar: root.bar
            owner: root
            open: root.detailsOpen
            contentWidth: fittedContentWidth(Commons.Style.space(360))
            contentHeight: fittedContentHeight(content.implicitHeight)
            Flickable {
                id: cardScroll
                width: parent.width
                height: parent.height
                contentHeight: content.implicitHeight
                flickableDirection: Flickable.VerticalFlick
                boundsBehavior: Flickable.StopAtBounds
                clip: true
                Controls.ScrollBar.vertical: Controls.ScrollBar {}

                Column {
                    id: content
                    width: cardScroll.width
                    spacing: Commons.Style.space(8)
                    Row {
                        width: parent.width
                        spacing: Commons.Style.space(8)
                        JobFinderIcon {
                            anchors.verticalCenter: parent.verticalCenter
                            iconSize: Commons.Style.font.subtitle
                            color: Commons.Color.popups.text
                            sparkColor: Commons.Color.accent
                        }
                        DetailLabel {
                            width: parent.width - Commons.Style.font.subtitle - parent.spacing
                            anchors.verticalCenter: parent.verticalCenter
                            text: root.title
                            font.pixelSize: Commons.Style.font.subtitle
                            font.bold: true
                        }
                    }
                    DetailLabel {
                        text: root.unavailable ? strings.t("checkDatabase")
                            : root.origin ? strings.t("started").arg(root.timeAt(root.snapshot.started_at))
                            : strings.t("idle")
                    }
                    DetailLabel {
                        visible: root.activeScan
                        text: root.phaseText
                        font.bold: true
                    }
                    Rectangle {
                        id: track
                        visible: root.activeScan
                        width: parent.width
                        height: Commons.Style.space(5)
                        radius: height / 2
                        color: Qt.alpha(Commons.Color.popups.text, 0.18)
                        clip: true
                        Accessible.role: Accessible.ProgressBar
                        Accessible.name: root.phaseText

                        Rectangle {
                            id: fill
                            height: parent.height
                            radius: height / 2
                            color: Commons.Color.accent
                            width: root.progress
                                ? track.width * Math.min(1, root.progress.completed / root.progress.total)
                                : root.paused || root.waiting || root.stopping ? 0 : track.width * 0.25
                            NumberAnimation on x {
                                running: track.visible && !root.progress && !root.paused && !root.waiting && !root.stopping
                                    && Commons.Style.duration(1200) > 0
                                from: 0
                                to: track.width - fill.width
                                duration: Commons.Style.duration(1200)
                                loops: Animation.Infinite
                            }
                            x: 0
                        }
                    }
                    DetailLabel {
                        visible: !!(root.activity && root.activity.searches && root.activity.searches.total > 0)
                        text: visible ? root.progressText("searchProgress", root.activity.searches) : ""
                    }
                    DetailLabel {
                        visible: !!(root.activity && root.activity.posts && root.activity.posts.total > 0)
                        text: visible ? root.progressText("postProgress", root.activity.posts) : ""
                    }
                    DetailLabel {
                        visible: !!(root.activity && root.activity.model) && !root.waiting
                        text: visible ? strings.t("model").arg(root.providerName(root.activity.model.provider))
                            .arg(root.activity.model.name) : ""
                    }
                    DetailLabel {
                        visible: !!(root.activity && root.activity.model) && !root.waiting
                        text: visible ? strings.t("reason." + root.activity.model.reason) : ""
                        font.pixelSize: Commons.Style.font.caption
                    }
                    DetailLabel {
                        visible: root.activeScan && root.waiting
                        text: strings.t("waitReason")
                        font.pixelSize: Commons.Style.font.caption
                    }
                    DetailLabel {
                        visible: root.activeScan && !root.activity && !!root.snapshot.last_provider
                        text: visible ? strings.t("lastModel").arg(root.snapshot.last_provider) : ""
                    }
                    DetailLabel {
                        visible: !!(root.snapshot && root.snapshot.snoozed_until)
                        text: visible ? strings.t("until").arg(root.timeAt(root.snapshot.snoozed_until)) : ""
                    }
                    Row {
                        width: parent.width
                        visible: root.activeScan
                        spacing: Commons.Style.space(8)
                        ActionButton {
                            width: (parent.width - parent.spacing) / 2
                            text: strings.t(root.paused ? "resume" : "pause")
                            enabled: !root.stopping && !request.running
                            onClicked: root.run(root.paused ? "scan-resume" : "scan-pause")
                        }
                        ActionButton {
                            width: (parent.width - parent.spacing) / 2
                            text: strings.t("stop")
                            enabled: !root.stopping && !request.running
                            onClicked: root.run("scan-stop")
                        }
                    }
                    ActionButton {
                        width: parent.width
                        visible: !root.activeScan && !!root.snapshot
                        text: root.startingManualScan ? strings.t("startingManualScan") : strings.t("manualScan")
                        enabled: !root.startingManualScan && !request.running
                        onClicked: root.startManualScan()
                    }
                    Rectangle {
                        width: parent.width
                        height: 1
                        color: Qt.alpha(Commons.Color.popups.text, 0.18)
                    }
                    Row {
                        width: parent.width
                        spacing: Commons.Style.space(8)
                        DetailLabel {
                            width: markAllReadButton.visible
                                ? Math.max(0, parent.width - markAllReadButton.implicitWidth - parent.spacing)
                                : parent.width
                            anchors.verticalCenter: parent.verticalCenter
                            text: root.unreadCount > 0
                                ? strings.t("notificationsUnread").arg(Commons.I18n.formatNumber(root.unreadCount))
                                : strings.t("notifications")
                            font.bold: true
                            wrapMode: Text.NoWrap
                            maximumLineCount: 1
                            elide: Text.ElideRight
                        }
                        ActionButton {
                            id: markAllReadButton
                            visible: root.unreadCount > 0
                            anchors.verticalCenter: parent.verticalCenter
                            fontSize: Commons.Style.font.caption
                            horizontalPadding: Commons.Style.space(8)
                            verticalPadding: Commons.Style.space(3)
                            text: strings.t("markAllRead")
                            enabled: !notificationRequest.running
                            onClicked: root.markAllNotificationsRead()
                        }
                    }
                    DetailLabel {
                        visible: root.notificationItems.length === 0
                        text: !root.notificationsLoaded ? strings.t("notificationsLoading")
                            : root.notifications ? strings.t("notificationsEmpty") : strings.t("notificationsUnavailable")
                    }
                    Flickable {
                        id: notificationList
                        width: parent.width
                        height: visible ? Math.min(contentHeight, Commons.Style.space(185)) : 0
                        visible: root.notificationItems.length > 0
                        contentHeight: notificationColumn.implicitHeight
                        clip: true
                        boundsBehavior: Flickable.StopAtBounds
                        flickableDirection: Flickable.VerticalFlick
                        Controls.ScrollBar.vertical: Controls.ScrollBar {}

                        Column {
                            id: notificationColumn
                            width: notificationList.width - Commons.Style.space(12)
                            spacing: Commons.Style.space(4)

                            Repeater {
                                model: root.notificationItems

                                delegate: Rectangle {
                                    id: notificationRow
                                    required property var modelData
                                    readonly property bool unread: !modelData.read
                                    readonly property bool clickable: unread || !!(modelData.link)
                                    width: notificationColumn.width
                                    implicitHeight: notificationBody.implicitHeight + Commons.Style.space(12)
                                    height: implicitHeight
                                    radius: Commons.Style.cornerRadius
                                    activeFocusOnTab: clickable
                                    color: notificationMouse.pressed
                                        ? Commons.Style.pressedFillFor(Commons.Color.popups.text, Commons.Color.accent)
                                        : (notificationMouse.containsMouse || activeFocus)
                                            ? Commons.Style.hoverFillFor(Commons.Color.popups.text, Commons.Color.accent)
                                            : unread ? Qt.alpha(Commons.Color.accent, 0.08) : "transparent"
                                    scale: notificationMouse.pressed ? 0.985 : 1

                                    Behavior on color {
                                        ColorAnimation { duration: Commons.Style.duration(120) }
                                    }
                                    Behavior on scale {
                                        NumberAnimation {
                                            duration: Commons.Style.duration(160)
                                            easing.type: Easing.Bezier
                                            easing.bezierCurve: Commons.Style.easeOut
                                        }
                                    }

                                    Keys.onReturnPressed: if (clickable) root.openNotification(modelData)
                                    Keys.onEnterPressed: if (clickable) root.openNotification(modelData)
                                    Keys.onSpacePressed: if (clickable) root.openNotification(modelData)

                                    Row {
                                        id: notificationBody
                                        anchors.left: parent.left
                                        anchors.right: parent.right
                                        anchors.verticalCenter: parent.verticalCenter
                                        anchors.leftMargin: Commons.Style.space(8)
                                        anchors.rightMargin: Commons.Style.space(8)
                                        spacing: Commons.Style.space(8)

                                        Rectangle {
                                            id: notificationDot
                                            width: Commons.Style.space(6)
                                            height: width
                                            radius: width / 2
                                            y: Commons.Style.space(5)
                                            color: root.notificationDotColor(notificationRow.modelData.kind)
                                            opacity: notificationRow.unread ? 1.0 : 0.45
                                        }

                                        Column {
                                            width: Math.max(0, parent.width - notificationDot.width - parent.spacing)
                                            spacing: Commons.Style.space(2)

                                            Row {
                                                width: parent.width
                                                spacing: Commons.Style.space(6)

                                                DetailLabel {
                                                    width: Math.max(0, parent.width - notificationTimeLabel.implicitWidth - parent.spacing)
                                                    text: notificationRow.modelData.title || ""
                                                    font.bold: notificationRow.unread
                                                    wrapMode: Text.NoWrap
                                                    maximumLineCount: 1
                                                    elide: Text.ElideRight
                                                }
                                                DetailLabel {
                                                    id: notificationTimeLabel
                                                    width: implicitWidth
                                                    text: root.notificationTime(notificationRow.modelData.created_at)
                                                    font.pixelSize: Commons.Style.font.caption
                                                    color: Qt.alpha(Commons.Color.popups.text, 0.65)
                                                    wrapMode: Text.NoWrap
                                                }
                                            }
                                            DetailLabel {
                                                width: parent.width
                                                visible: text !== ""
                                                text: notificationRow.modelData.text || ""
                                                font.pixelSize: Commons.Style.font.caption
                                                color: Qt.alpha(Commons.Color.popups.text, notificationRow.unread ? 0.85 : 0.65)
                                                maximumLineCount: 2
                                                elide: Text.ElideRight
                                            }
                                        }
                                    }

                                    MouseArea {
                                        id: notificationMouse
                                        anchors.fill: parent
                                        scale: 1 / parent.scale
                                        hoverEnabled: true
                                        enabled: notificationRow.clickable
                                        cursorShape: notificationRow.clickable ? Qt.PointingHandCursor : Qt.ArrowCursor
                                        onClicked: root.openNotification(notificationRow.modelData)
                                    }
                                }
                            }
                        }
                    }
                    Rectangle {
                        width: parent.width
                        height: 1
                        color: Qt.alpha(Commons.Color.popups.text, 0.18)
                    }
                    DetailLabel {
                        text: strings.t("liveTasks")
                        font.bold: true
                    }
                    DetailLabel {
                        visible: root.taskRows.length === 0
                        text: !root.tasksLoaded ? strings.t("loadingTasks")
                            : root.desktopTasks ? strings.t("noTasks") : strings.t("tasksUnavailable")
                    }
                    Flickable {
                        id: taskList
                        width: parent.width
                        height: visible ? Math.min(contentHeight, Commons.Style.space(155)) : 0
                        visible: root.taskRows.length > 0
                        contentHeight: taskColumn.implicitHeight
                        clip: true
                        boundsBehavior: Flickable.StopAtBounds
                        flickableDirection: Flickable.VerticalFlick
                        Controls.ScrollBar.vertical: Controls.ScrollBar {}

                        Column {
                            id: taskColumn
                            width: taskList.width - Commons.Style.space(12)
                            spacing: Commons.Style.space(4)

                            Repeater {
                                model: root.taskRows

                                delegate: Column {
                                    id: taskRow
                                    required property var modelData
                                    width: taskColumn.width
                                    leftPadding: Commons.Style.space(12) * Math.min(3, modelData.depth)
                                    spacing: Commons.Style.space(2)

                                    DetailLabel {
                                        width: taskRow.width - taskRow.leftPadding
                                        text: root.taskMeta(taskRow.modelData)
                                            ? taskRow.modelData.kind + " · " + root.taskMeta(taskRow.modelData)
                                            : taskRow.modelData.kind
                                        font.bold: true
                                        maximumLineCount: 1
                                        elide: Text.ElideRight
                                    }
                                    DetailLabel {
                                        width: taskRow.width - taskRow.leftPadding
                                        visible: text !== ""
                                        text: taskRow.modelData.what || ""
                                        font.pixelSize: Commons.Style.font.caption
                                        maximumLineCount: 2
                                        elide: Text.ElideRight
                                    }
                                }
                            }
                        }
                    }
                    DetailLabel {
                        visible: !!(root.desktopTasks && root.desktopTasks.total > root.taskRows.length)
                        text: visible ? strings.t("moreTasks").arg(Commons.I18n.formatNumber(
                            root.desktopTasks.total - root.taskRows.length)) : ""
                        font.pixelSize: Commons.Style.font.caption
                    }
                    ActionButton {
                        width: parent.width
                        text: strings.t("taskManager")
                        onClicked: root.launch("task-manager")
                    }
                    Rectangle {
                        width: parent.width
                        height: 1
                        color: Qt.alpha(Commons.Color.popups.text, 0.18)
                    }
                    Row {
                        width: parent.width
                        spacing: Commons.Style.space(8)
                        DetailLabel {
                            width: Math.max(0, parent.width - openShortlistButton.implicitWidth - parent.spacing)
                            anchors.verticalCenter: parent.verticalCenter
                            text: strings.t("shortlistedJobs")
                            font.bold: true
                            wrapMode: Text.NoWrap
                            maximumLineCount: 1
                            elide: Text.ElideRight
                        }
                        ActionButton {
                            id: openShortlistButton
                            anchors.verticalCenter: parent.verticalCenter
                            fontSize: Commons.Style.font.caption
                            horizontalPadding: Commons.Style.space(8)
                            verticalPadding: Commons.Style.space(3)
                            text: strings.t("openShortlist")
                            onClicked: root.launch("open", ["match?list=shortlist"])
                        }
                    }
                    Row {
                        width: parent.width
                        visible: root.lastRejectedJob !== null
                        spacing: Commons.Style.space(8)
                        DetailLabel {
                            width: Math.max(0, parent.width - undoRejectButton.implicitWidth - parent.spacing)
                            anchors.verticalCenter: parent.verticalCenter
                            text: root.lastRejectedJob ? strings.t("rejectedShortlist").arg(root.lastRejectedJob.title) : ""
                            font.pixelSize: Commons.Style.font.caption
                            color: Qt.alpha(Commons.Color.popups.text, 0.78)
                            wrapMode: Text.NoWrap
                            maximumLineCount: 1
                            elide: Text.ElideRight
                        }
                        ActionButton {
                            id: undoRejectButton
                            anchors.verticalCenter: parent.verticalCenter
                            fontSize: Commons.Style.font.caption
                            horizontalPadding: Commons.Style.space(8)
                            verticalPadding: Commons.Style.space(3)
                            text: strings.t("undo")
                            enabled: !shortlistRequest.running
                            onClicked: root.undoRejectShortlistJob()
                        }
                    }
                    DetailLabel {
                        visible: !root.shortlist || root.shortlist.length === 0
                        text: !root.shortlistLoaded ? strings.t("shortlistLoading")
                            : root.shortlist ? strings.t("shortlistEmpty") : strings.t("shortlistUnavailable")
                    }
                    Repeater {
                        model: root.shortlist || []
                        delegate: Column {
                            id: job
                            required property var modelData
                            width: content.width
                            spacing: Commons.Style.space(2)
                            readonly property bool hasId: typeof modelData.id === "number" && modelData.id > 0
                            readonly property string titleText: modelData.title || strings.t("untitledJob")
                            readonly property bool hasLink: /^https?:\/\//i.test(modelData.url || "")
                            readonly property string scoreText: strings.t("jobScore").arg(
                                Commons.I18n.formatNumber(modelData.score))

                            Row {
                                width: parent.width
                                spacing: Commons.Style.space(4)

                                ActionButton {
                                    id: mainJobButton
                                    width: Math.max(0, parent.width
                                        - (webLinkButton.visible ? webLinkButton.implicitWidth + parent.spacing : 0)
                                        - (rejectButton.visible ? rejectButton.implicitWidth + parent.spacing : 0))
                                    visible: job.hasId || job.hasLink
                                    leftAlign: true
                                    text: strings.t("shortlistRow").arg(job.scoreText).arg(job.titleText)
                                    tooltipText: job.hasId ? strings.t("openInJobFinder") : strings.t("openJobPosting")
                                    onClicked: job.hasId
                                        ? root.launch("open", ["match/" + String(job.modelData.id)])
                                        : Qt.openUrlExternally(job.modelData.url)
                                }
                                DetailLabel {
                                    width: parent.width
                                    visible: !job.hasId && !job.hasLink
                                    text: strings.t("shortlistRow").arg(job.scoreText).arg(job.titleText)
                                    wrapMode: Text.NoWrap
                                    maximumLineCount: 1
                                    elide: Text.ElideRight
                                }
                                ActionButton {
                                    id: webLinkButton
                                    visible: job.hasId && job.hasLink
                                    height: mainJobButton.implicitHeight
                                    horizontalPadding: Commons.Style.space(7)
                                    iconText: "󰏌"
                                    iconSize: Commons.Style.font.body
                                    tooltipText: strings.t("openJobPosting")
                                    onClicked: Qt.openUrlExternally(job.modelData.url)
                                }
                                ActionButton {
                                    id: rejectButton
                                    visible: job.hasId
                                    height: mainJobButton.implicitHeight
                                    horizontalPadding: Commons.Style.space(7)
                                    iconText: "✕"
                                    iconSize: Commons.Style.font.body
                                    tooltipText: strings.t("rejectMatch")
                                    enabled: !shortlistRequest.running
                                    onClicked: root.rejectShortlistJob(job.modelData)
                                }
                            }
                            DetailLabel {
                                visible: text !== ""
                                text: job.modelData.company || ""
                                font.pixelSize: Commons.Style.font.caption
                                color: Qt.alpha(Commons.Color.popups.text, 0.72)
                                maximumLineCount: 1
                                elide: Text.ElideRight
                            }
                        }
                    }
                    ActionButton {
                        width: parent.width
                        visible: !!root.snapshot
                        text: strings.t("snooze")
                        enabled: !request.running
                        onClicked: root.run("scan-snooze")
                    }
                    DetailLabel {
                        visible: root.failedAction !== ""
                        text: root.failedAction
                        font.pixelSize: Commons.Style.font.caption
                    }
                    DetailLabel {
                        visible: !!root.snapshot
                        font.pixelSize: Commons.Style.font.caption
                        text: strings.t("snoozeHint")
                    }
                }
            }
        }
    }

    component ActionButton: Ui.Button {
        foreground: Commons.Color.popups.text
        bordered: true
        focusable: true
    }

    component DetailLabel: Text {
        width: parent.width
        wrapMode: Text.Wrap
        textFormat: Text.PlainText
        color: Commons.Color.popups.text
        font.family: Commons.Style.font.family
        font.pixelSize: Commons.Style.font.body
    }
}
