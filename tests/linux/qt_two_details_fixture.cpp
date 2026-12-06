#include <QAccessible>
#include <QApplication>
#include <QFile>
#include <QGroupBox>
#include <QIcon>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QPixmap>
#include <QPushButton>
#include <QScreen>
#include <QTextStream>
#include <QTimer>
#include <array>

int main(int argc, char **argv) {
    QApplication app(argc, argv);
    if (argc < 2) return 2;
    QAccessible::setActive(true);
    app.setApplicationName("AAD Two Details Trial");
    // Optional third argument: a JSONL file that records which button the
    // accessibility Press action reached, so the harness can prove an invoke
    // landed on the intended panel and not the adjacent one.
    const QString pressLog = argc >= 3 ? QString::fromLocal8Bit(argv[2]) : QString();

    QWidget window;
    window.setWindowTitle("AAD Two Details Trial");
    window.setAccessibleName(window.windowTitle());
    window.setFixedSize(560, 220);

    const std::array<QString, 2> titles{QStringLiteral("销售面板"), QStringLiteral("库存面板")};
    const std::array<QColor, 2> colors{QColor("#df2134"), QColor("#156cdb")};
    std::array<QPushButton *, 2> buttons{};
    for (int i = 0; i < int(titles.size()); ++i) {
        auto *panel = new QGroupBox(titles[i], &window);
        panel->setAccessibleName(titles[i]);
        panel->setGeometry(20 + i * 280, 20, 240, 175);
        auto *button = new QPushButton(QStringLiteral("详情"), panel);
        button->setAccessibleName(QStringLiteral("详情"));
        button->setGeometry(30, 64, 180, 55);
        QPixmap swatch(24, 24);
        swatch.fill(colors[i]);
        button->setIcon(QIcon(swatch));
        button->setIconSize(swatch.size());
        buttons[i] = button;
        QObject::connect(button, &QPushButton::clicked, &window,
                         [pressLog, title = titles[i]] {
                             if (pressLog.isEmpty()) return;
                             QFile log(pressLog);
                             if (!log.open(QIODevice::Append | QIODevice::Text)) return;
                             const QJsonObject entry{
                                 {"panel", title},
                                 {"name", QStringLiteral("详情")},
                             };
                             log.write(QJsonDocument(entry).toJson(QJsonDocument::Compact));
                             log.write("\n");
                         });
    }

    window.show();
    QTimer::singleShot(600, &window, [&] {
        QJsonArray entries;
        for (int i = 0; i < int(titles.size()); ++i) {
            const auto *access = QAccessible::queryAccessibleInterface(buttons[i]);
            if (!access || !access->parent()) {
                app.exit(3);
                return;
            }
            const QRect rect = access->rect();
            entries.append(QJsonObject{
                {"accessible_name", access->text(QAccessible::Name)},
                {"accessible_parent", access->parent()->text(QAccessible::Name)},
                {"qt_accessible_role", static_cast<int>(access->role())},
                {"swatch_rgb", colors[i].name()},
                {"global_bounds", QJsonArray{rect.x(), rect.y(), rect.width(), rect.height()}}
            });
        }
        if (!window.screen()->grabWindow(window.winId()).save(QString::fromLocal8Bit(argv[1]))) {
            app.exit(4);
            return;
        }
        QTextStream(stdout) << QJsonDocument(entries).toJson(QJsonDocument::Compact) << '\n' << Qt::flush;
    });
    return app.exec();
}
