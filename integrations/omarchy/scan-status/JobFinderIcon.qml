import QtQuick
import QtQuick.Shapes
import qs.Commons as Commons

Item {
    id: root

    property real iconSize: Commons.Style.font.icon
    property color color: Commons.Color.foreground
    property color sparkColor: color

    width: iconSize
    height: iconSize
    implicitWidth: iconSize
    implicitHeight: iconSize

    Shape {
        anchors.fill: parent
        antialiasing: true
        preferredRendererType: Shape.CurveRenderer

        // Open magnifying glass lens arc (matching site/favicon.svg)
        ShapePath {
            fillColor: "transparent"
            strokeColor: root.color
            strokeWidth: Math.max(1.5, root.iconSize * 0.1202)
            capStyle: ShapePath.RoundCap

            PathAngleArc {
                centerX: root.width * 0.4221
                centerY: root.height * 0.5060
                radiusX: root.width * 0.2900
                radiusY: root.height * 0.2900
                startAngle: 2
                sweepAngle: 266
                moveToStart: true
            }
        }

        // Magnifying glass handle along the 45-degree radial
        ShapePath {
            fillColor: "transparent"
            strokeColor: root.color
            strokeWidth: Math.max(1.6, root.iconSize * 0.1326)
            capStyle: ShapePath.RoundCap
            startX: root.width * 0.6271
            startY: root.height * 0.7111

            PathLine {
                x: root.width * 0.8498
                y: root.height * 0.9337
            }
        }

        // Four-point match spark nestled in the lens opening
        ShapePath {
            id: spark
            readonly property real sx: root.width * 0.7209
            readonly property real sy: root.height * 0.2072
            readonly property real sr: root.width * 0.2072
            readonly property real sc: root.width * 0.0518

            fillColor: root.sparkColor
            strokeColor: "transparent"
            strokeWidth: 0
            startX: spark.sx
            startY: spark.sy - spark.sr

            PathQuad { x: spark.sx + spark.sr; y: spark.sy; controlX: spark.sx + spark.sc; controlY: spark.sy - spark.sc }
            PathQuad { x: spark.sx; y: spark.sy + spark.sr; controlX: spark.sx + spark.sc; controlY: spark.sy + spark.sc }
            PathQuad { x: spark.sx - spark.sr; y: spark.sy; controlX: spark.sx - spark.sc; controlY: spark.sy + spark.sc }
            PathQuad { x: spark.sx; y: spark.sy - spark.sr; controlX: spark.sx - spark.sc; controlY: spark.sy - spark.sc }
        }
    }
}
