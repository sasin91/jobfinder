import QtQuick
import QtQuick.Controls as Controls
import Quickshell
import Quickshell.Io
import qs.Commons as Commons
import qs.Ui as Ui

Ui.BarWidget {
    id: root
    moduleName: "jobfinder.scan"
    property var snapshot: null
    property var desktopTasks: null
    property var shortlist: null
    property bool shortlistLoaded: false
    property bool tasksLoaded: false
    property real tasksTime: 0
    readonly property var taskRows: desktopTasks ? desktopTasks.tasks : []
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
    readonly property var progress: !activity || ["checking_inbox", "checking_open"].includes(activity.phase) ? null
        : activity.posts && activity.posts.total > 0 ? activity.posts
        : activity.searches && activity.searches.total > 0 ? activity.searches : null
    readonly property string phaseText: stopping ? strings.t("stopping")
        : paused ? strings.t("paused")
        : waiting ? strings.t("waiting")
        : activity ? strings.t("phase." + activity.phase) : strings.t("legacyRunning")
    readonly property string statusText: (root.activeScan && (root.stopping || root.paused || root.waiting)
        ? root.phaseText : root.title)
        + (root.progress ? " · " + root.progressText("compactProgress", root.progress) : "")
    property string failedAction: ""
    readonly property var clockLocale: Qt.locale(Commons.I18n.formatLocale)
    property bool detailsOpen: false
    implicitWidth: button.implicitWidth
    implicitHeight: button.implicitHeight

    function close() { detailsOpen = false }

    function timeAt(timestamp) {
        return new Date(timestamp * 1000).toLocaleTimeString(clockLocale, Locale.ShortFormat)
    }

    Commons.Translations {
        id: strings
        directory: Qt.resolvedUrl("i18n")
    }

    function command(action) {
        const defaults = installDefaults()
        const args = [setting("executable", defaults.executable || "jobfinder"), action]
        if (action === "task-manager" || action === "live-tasks") {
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

    function launch(action) {
        Quickshell.execDetached(command(action))
        if (action === "task-manager") close()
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
        stdout: StdioCollector { id: shortlistResponse; waitForEnd: true }
        onExited: code => {
            try {
                const rows = code === 0 ? JSON.parse(shortlistResponse.text) : null
                root.shortlist = Array.isArray(rows) ? rows : null
            } catch (e) {
                root.shortlist = null
            }
            root.shortlistLoaded = true
        }
    }

    Timer {
        interval: 10000
        running: root.detailsOpen
        repeat: true
        triggeredOnStart: true
        onTriggered: {
            if (shortlistRequest.running) return
            shortlistRequest.command = root.command("widget-shortlist")
            shortlistRequest.running = true
        }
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
    Timer {
        interval: root.activeScan || root.detailsOpen ? 2000 : 10000
        running: true
        repeat: true
        triggeredOnStart: true
        onTriggered: root.run("scan-status")
    }
    Ui.BarIconButton {
        id: button
        anchors.fill: parent
        bar: root.bar
        labelText: root.activeScan && (!root.bar || !root.bar.vertical) ? root.statusText : ""
        tooltipText: root.statusText
        active: root.unavailable
        dimmed: !root.activeScan && !!(root.snapshot && root.snapshot.snoozed_until)
        pressFeedbackButtons: Qt.LeftButton
        iconComponent: Component {
            JobFinderIcon {
                iconSize: button.opticalSize
                color: button.active && button.useActiveColor ? button.activeColor : button.foreground
                sparkColor: root.activeScan && !root.paused && !root.waiting && !root.stopping
                    ? Commons.Color.accent : color
            }
        }
        onPressed: function(mouseButton) {
            if (mouseButton !== Qt.LeftButton) return
            root.detailsOpen = !root.detailsOpen
            if (root.detailsOpen) root.run("scan-status")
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
                DetailLabel {
                    text: strings.t("shortlistedJobs")
                    font.bold: true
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
                        readonly property string titleText: modelData.title || strings.t("untitledJob")
                        readonly property bool hasLink: /^https?:\/\//i.test(modelData.url || "")
                        readonly property string scoreText: strings.t("jobScore").arg(
                            Commons.I18n.formatNumber(modelData.score))

                        ActionButton {
                            width: parent.width
                            visible: job.hasLink
                            leftAlign: true
                            text: strings.t("shortlistRow").arg(job.scoreText).arg(job.titleText)
                            onClicked: Qt.openUrlExternally(job.modelData.url)
                        }
                        DetailLabel {
                            visible: !job.hasLink
                            text: strings.t("shortlistRow").arg(job.scoreText).arg(job.titleText)
                            maximumLineCount: 1
                            elide: Text.ElideRight
                        }
                        DetailLabel {
                            visible: text !== ""
                            text: job.modelData.company || ""
                            font.pixelSize: Commons.Style.font.caption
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
