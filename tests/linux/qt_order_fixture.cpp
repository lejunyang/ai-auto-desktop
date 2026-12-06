#include <QAccessible>
#include <QApplication>
#include <QColor>
#include <QFile>
#include <QGroupBox>
#include <QIcon>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QPixmap>
#include <QPushButton>
#include <QSocketNotifier>
#include <QTextStream>
#include <QTimer>
#include <QWidget>

#include <array>
#include <cstdio>
#include <unistd.h>

struct Panel {
    QString name;
    QString title;
    QColor marker;
    QGroupBox *group;
    QPushButton *button;
};

int main(int argc, char **argv) {
    QApplication app(argc, argv);
    QAccessible::setActive(true);
    const QString name = QStringLiteral("aad-qt-order-trial");
    app.setApplicationName(name);
    app.setStyle(QStringLiteral("Fusion"));
    const QString folder = app.arguments().at(1);
    // Optional third argument: a JSONL file recording which panel's button an
    // accessibility invoke reached, so a within selector can be checked against
    // the adjacent panel rather than only by screenshot colour.
    const QString pressLog = app.arguments().size() > 2 ? app.arguments().at(2) : QString();

    QWidget window;
    window.setWindowTitle(name);
    window.setAccessibleName(name);
    window.setFixedSize(520, 170);
    std::array<Panel, 2> panels{{
        {QStringLiteral("甲面板"), QStringLiteral("Panel A"), QColor(210, 55, 82), nullptr, nullptr},
        {QStringLiteral("乙面板"), QStringLiteral("Panel B"), QColor(22, 140, 83), nullptr, nullptr}
    }};
    for (auto &panel : panels) {
        panel.group = new QGroupBox(panel.title, &window);
        panel.group->setAccessibleName(panel.name);
        panel.group->resize(225, 122);
        panel.button = new QPushButton(QStringLiteral("Details"), panel.group);
        panel.button->setAccessibleName(QStringLiteral("详情"));
        panel.button->setGeometry(27, 39, 172, 55);
        QPixmap marker(30, 20);
        marker.fill(panel.marker);
        panel.button->setIcon(QIcon(marker));
        panel.button->setIconSize(marker.size());
        QObject::connect(panel.button, &QPushButton::clicked, &window,
                         [pressLog, name = panel.name] {
                             if (pressLog.isEmpty()) return;
                             QFile log(pressLog);
                             if (!log.open(QIODevice::Append | QIODevice::Text)) return;
                             const QJsonObject entry{
                                 {"panel", name},
                                 {"name", QStringLiteral("详情")},
                             };
                             log.write(QJsonDocument(entry).toJson(QJsonDocument::Compact));
                             log.write("\n");
                         });
    }
    const auto place = [&](bool swapped) {
        for (int index = 0; index < 2; ++index) {
            auto *group = panels.at(swapped ? 1 - index : index).group;
            group->move(22 + 250 * index, 24);
            // QWidget::raise also puts the widget last among QObject children.
            group->raise();
        }
    };
    const auto ready = [&](const QString &phase) {
        if (!window.grab().save(folder + '/' + phase + QStringLiteral("-fixture.png"))) {
            std::fputs("could not save fixture image\n", stderr);
            app.exit(1);
            return;
        }
        QJsonArray order;
        if (panels[0].group->x() < panels[1].group->x()) {
            order = QJsonArray{panels[0].name, panels[1].name};
        } else {
            order = QJsonArray{panels[1].name, panels[0].name};
        }
        QJsonArray childOrder;
        for (auto *child : window.children()) {
            if (auto *group = qobject_cast<QGroupBox *>(child)) {
                childOrder.append(group->accessibleName());
            }
        }
        QJsonObject info;
        for (const auto &panel : panels) {
            info.insert(panel.name, QJsonObject{
                {"panel_title", panel.group->title()},
                {"button_accessible_name", panel.button->accessibleName()},
                {"marker_rgb", QJsonArray{panel.marker.red(), panel.marker.green(), panel.marker.blue()}},
                {"button_size", QJsonArray{panel.button->width(), panel.button->height()}}
            });
        }
        const QJsonObject snapshot{
            {"phase", phase},
            {"qt", QString::fromUtf8(qVersion())},
            {"pid", static_cast<int>(getpid())},
            {"left_to_right", order},
            {"qt_child_order", childOrder},
            {"panels", info}
        };
        auto json = QJsonDocument(snapshot).toJson(QJsonDocument::Compact);
        std::fputs(json.constData(), stdout);
        std::fputc('\n', stdout);
        std::fflush(stdout);
    };
    place(false);
    window.show();
    QSocketNotifier notifier(STDIN_FILENO, QSocketNotifier::Read);
    QObject::connect(&notifier, &QSocketNotifier::activated, [&] {
        QTextStream input(stdin, QIODevice::ReadOnly);
        if (input.readLine() != QStringLiteral("swap")) {
            app.quit();
            return;
        }
        place(true);
        QTimer::singleShot(450, [&] { ready(QStringLiteral("after")); });
    });
    QTimer::singleShot(700, [&] { ready(QStringLiteral("before")); });
    return app.exec();
}
