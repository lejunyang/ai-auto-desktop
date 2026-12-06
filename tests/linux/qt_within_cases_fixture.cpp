// Real AT-SPI fixture for the T7 acceptance run.
//
// Baseline mirrors the original qt-two-details fixture: one window whose
// accessible name is the application title, a sales panel and a stock panel,
// each holding one push button named "详情" with a coloured icon swatch.
//
// argv: <output-folder> <mode>
//   baseline | dup-container | dup-leaf | missing-container
//   rename | move | replace          (mutate when "go" arrives on stdin)
//
// Every phase prints one compact JSON line to stdout so the harness can wait
// for the accessibility tree to settle without sleeping blindly.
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
    QColor marker;
    QGroupBox *group = nullptr;
    QPushButton *button = nullptr;
};

static const QColor kSales(223, 33, 52);   // #df2134
static const QColor kStock(21, 108, 219);  // #156cdb

static void emit_name(QWidget *widget) {
    QAccessibleEvent event(widget, QAccessible::NameChanged);
    QAccessible::updateAccessibility(&event);
}

int main(int argc, char **argv) {
    QApplication app(argc, argv);
    QAccessible::setActive(true);
    app.setApplicationName(QStringLiteral("AAD Within Cases Trial"));
    app.setStyle(QStringLiteral("Fusion"));
    if (app.arguments().size() < 3) return 2;
    const QString folder = app.arguments().at(1);
    const QString mode = app.arguments().at(2);
    // Optional fourth argument: a JSONL file recording which button an
    // accessibility invoke reached.  A refused write must leave it empty.
    const QString pressLog = app.arguments().size() > 3 ? app.arguments().at(3) : QString();

    QWidget window;
    window.setWindowTitle(QStringLiteral("AAD Within Cases Trial"));
    window.setAccessibleName(window.windowTitle());
    window.setFixedSize(560, 420);

    std::array<Panel, 2> panels{{
        {QStringLiteral("销售面板"), kSales},
        {QStringLiteral("库存面板"), kStock},
    }};

    const auto fill_button = [pressLog](Panel &panel, QGroupBox *group, int x, int y, int w, int h) {
        panel.group = group;
        panel.button = new QPushButton(QStringLiteral("详情"), group);
        panel.button->setAccessibleName(QStringLiteral("详情"));
        panel.button->setGeometry(x, y, w, h);
        QPixmap swatch(24, 24);
        swatch.fill(panel.marker);
        panel.button->setIcon(QIcon(swatch));
        panel.button->setIconSize(swatch.size());
        panel.button->show();
        QObject::connect(panel.button, &QPushButton::clicked, panel.button,
                         [pressLog, name = panel.name] {
                             if (pressLog.isEmpty()) return;
                             QFile log(pressLog);
                             if (!log.open(QIODevice::Append | QIODevice::Text)) return;
                             const QJsonObject entry{{"panel", name}};
                             log.write(QJsonDocument(entry).toJson(QJsonDocument::Compact));
                             log.write("\n");
                         });
    };

    const auto make_panel = [&](Panel &panel, int x, int y) {
        auto *group = new QGroupBox(panel.name, &window);
        group->setAccessibleName(panel.name);
        group->setGeometry(x, y, 240, 175);
        fill_button(panel, group, 30, 64, 180, 55);
        group->show();
    };

    make_panel(panels[0], 20, 20);
    if (mode != QStringLiteral("missing-container")) {
        make_panel(panels[1], 300, 20);
    }

    if (mode == QStringLiteral("dup-container")) {
        auto *extra = new QGroupBox(QStringLiteral("库存面板"), &window);
        extra->setAccessibleName(QStringLiteral("库存面板"));
        extra->setGeometry(20, 220, 240, 175);
        Panel twin{QStringLiteral("库存面板"), kStock};
        fill_button(twin, extra, 30, 64, 180, 55);
        extra->show();
    } else if (mode == QStringLiteral("dup-leaf")) {
        auto *second = new QPushButton(QStringLiteral("详情"), panels[1].group);
        second->setAccessibleName(QStringLiteral("详情"));
        second->setGeometry(30, 125, 180, 35);
        second->show();
    }

    const auto ready = [&](const QString &phase) {
        QJsonArray listed;
        for (const auto &panel : panels) {
            if (!panel.group || panel.group->isHidden()) continue;
            listed.append(QJsonObject{
                {"panel_name", panel.group->accessibleName()},
                {"button_name", panel.button ? panel.button->accessibleName() : QString()},
                {"marker_rgb", QJsonArray{panel.marker.red(), panel.marker.green(), panel.marker.blue()}},
                {"button_size", QJsonArray{panel.button ? panel.button->width() : 0,
                                           panel.button ? panel.button->height() : 0}},
                {"button_parent", panel.button && panel.button->parent()
                                      ? panel.button->parentWidget()->accessibleName()
                                      : QString()},
            });
        }
        QJsonArray extra;
        for (auto *child : window.findChildren<QGroupBox *>()) {
            extra.append(child->accessibleName());
        }
        const QJsonObject snapshot{
            {"phase", phase},
            {"mode", mode},
            {"pid", static_cast<int>(getpid())},
            {"qt", QString::fromUtf8(qVersion())},
            {"panels", listed},
            {"group_names", extra},
        };
        const QByteArray json = QJsonDocument(snapshot).toJson(QJsonDocument::Compact);
        std::fputs(json.constData(), stdout);
        std::fputc('\n', stdout);
        std::fflush(stdout);
    };

    if (mode == QStringLiteral("rename") || mode == QStringLiteral("move") ||
        mode == QStringLiteral("replace")) {
        auto *notifier = new QSocketNotifier(STDIN_FILENO, QSocketNotifier::Read, &app);
        QObject::connect(notifier, &QSocketNotifier::activated, [&] {
            QTextStream input(stdin, QIODevice::ReadOnly);
            if (input.readLine() != QStringLiteral("go")) {
                app.quit();
                return;
            }
            notifier->setEnabled(false);
            if (mode == QStringLiteral("rename")) {
                panels[1].name = QStringLiteral("库存面板已改名");
                panels[1].group->setAccessibleName(panels[1].name);
                emit_name(panels[1].group);
            } else if (mode == QStringLiteral("move")) {
                auto *button = panels[1].button;
                button->setParent(&window);
                button->setGeometry(20, 230, 180, 55);
                button->show();
                QAccessibleEvent event(button, QAccessible::ParentChanged);
                QAccessible::updateAccessibility(&event);
            } else if (mode == QStringLiteral("replace")) {
                auto *old = panels[1].group;
                old->hide();
                old->deleteLater();
                Panel replacement{QStringLiteral("库存面板"), kStock};
                make_panel(replacement, 300, 20);
                panels[1] = replacement;
            }
            QTimer::singleShot(650, [&] { ready(QStringLiteral("after")); });
        });
    }

    window.show();
    QTimer::singleShot(700, [&] { ready(QStringLiteral("before")); });
    (void)folder;
    return app.exec();
}
