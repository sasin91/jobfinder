import QtQuick
import QtQuick.Controls
import Quickshell
import Quickshell.Io
import qs.Ui as Ui

Ui.BarWidget {
    id: root
    moduleName: "jobfinder.scan"
    property var snapshot: null
    property string issue: ""
    readonly property string origin: snapshot ? (snapshot.origin || "") : ""
    readonly property string title: origin === "manual" ? "Manual scan" : origin === "scheduled" ? "Scheduled scan"
        : snapshot && snapshot.snoozed_until ? "Scans snoozed" : "JobFinder"
    implicitWidth: label.implicitWidth + 12
    implicitHeight: label.implicitHeight + 4

    function run(action) {
        if (request.running) return
        const args = [setting("executable", "jobfinder"), action]
        const db = setting("database", "")
        if (db) args.push("--database", db)
        request.command = args
        request.running = true
    }
    Process {
        id: request
        stdout: StdioCollector { id: response; waitForEnd: true }
        onExited: (code, status) => {
            try {
                if (code !== 0) throw Error()
                root.snapshot = JSON.parse(response.text)
                root.issue = ""
            } catch (e) {
                root.snapshot = null
                root.issue = "Scan status unavailable. Check JobFinder and its database."
            }
        }
    }
    Timer {
        interval: 10000
        running: true
        repeat: true
        triggeredOnStart: true
        onTriggered: root.run("scan-status")
    }
    Text {
        id: label
        anchors.centerIn: parent
        text: root.title + (root.origin && root.snapshot.last_provider ? " · last: " + root.snapshot.last_provider : "")
        color: root.bar ? root.bar.foreground : "white"
    }
    TapHandler { onTapped: { details.visible = !details.visible; if (details.visible) root.run("scan-status") } }
    PopupWindow {
        id: details
        visible: false
        anchor.item: root
        anchor.edges: Edges.Bottom
        anchor.gravity: Edges.Bottom
        implicitWidth: 335
        implicitHeight: content.implicitHeight + 24
        color: "#202124"
        Column {
            id: content
            anchors.centerIn: parent
            width: parent.width - 24
            spacing: 8
            Label { text: root.origin ? root.title : "JobFinder scan details"; color: "white" }
            Label {
                width: parent.width
                wrapMode: Text.Wrap
                color: "white"
                text: root.issue || (root.origin
                    ? "Started " + new Date(root.snapshot.started_at * 1000).toLocaleTimeString()
                      + (root.snapshot.last_provider ? "\nLast model call: " + root.snapshot.last_provider : "\nNo model call recorded yet.")
                    : "No active scan.")
            }
            Label {
                visible: !!(root.snapshot && root.snapshot.snoozed_until)
                text: visible ? "Scheduled scans snoozed until " + new Date(root.snapshot.snoozed_until * 1000).toLocaleTimeString() : ""
                color: "white"
            }
            Label { width: parent.width; wrapMode: Text.Wrap; color: "white"; text: "Snooze asks a running scheduled scan to stop and delays scheduled starts. Manual scans continue." }
            Button { text: "Snooze scheduled scans for 1 hour"; enabled: !!root.snapshot && !request.running; onClicked: root.run("scan-snooze") }
            Button { text: "Close"; onClicked: details.visible = false }
        }
    }
}
