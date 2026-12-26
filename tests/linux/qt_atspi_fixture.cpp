#include <QApplication>
#include <QAccessible>
#include <QCheckBox>
#include <QLabel>
#include <QLineEdit>
#include <QPushButton>
#include <QTextStream>
#include <QVBoxLayout>
#include <QWidget>

namespace {
constexpr auto kApplicationName = "AAD Qt AT-SPI Fixture";
constexpr auto kEntryName = "Qt fixture text entry";
constexpr auto kTypeEntryName = "Qt fixture XTest text entry";
constexpr auto kButtonName = "Invoke Qt fixture button";
constexpr auto kStatusInitial = "Qt fixture status idle";
constexpr auto kStatusInvoked = "Qt fixture status invoked";
}

int main(int argc, char **argv) {
    QApplication application(argc, argv);
    QAccessible::setActive(true);
    application.setApplicationName(kApplicationName);
    application.setOrganizationName("ai-auto-desktop");

    QWidget window;
    window.setWindowTitle(kApplicationName);
    window.setAccessibleName(kApplicationName);
    window.setObjectName("qt-fixture-window");
    window.resize(420, 180);

    auto *layout = new QVBoxLayout(&window);

    auto *entry = new QLineEdit(&window);
    entry->setDragEnabled(true);
    entry->setText("Qt fixture initial text");
    entry->setAccessibleName(kEntryName);
    entry->setObjectName("qt-fixture-entry");
    layout->addWidget(entry);
    if (qEnvironmentVariableIsSet("AAD_TEST_REPORT_EDITS")) {
        QObject::connect(entry, &QLineEdit::textChanged, entry, [](const QString &value) {
            QTextStream(stdout) << "EDIT:" << value << "\n" << Qt::flush;
        });
    }

    auto *typeEntry = new QLineEdit(&window);
    typeEntry->setText("");
    typeEntry->setAccessibleName(kTypeEntryName);
    typeEntry->setObjectName("qt-fixture-xtest-entry");
    layout->addWidget(typeEntry);

    auto *button = new QPushButton("Invoke", &window);
    button->setAccessibleName(kButtonName);
    button->setObjectName("qt-fixture-button");
    layout->addWidget(button);

    auto *status = new QLabel(kStatusInitial, &window);
    status->setAccessibleName(kStatusInitial);
    status->setObjectName("qt-fixture-status");
    layout->addWidget(status);

    QObject::connect(button, &QPushButton::clicked, status, [status]() {
        status->setText(kStatusInvoked);
        status->setAccessibleName(kStatusInvoked);
    });

    auto *reset = new QPushButton("Reset status", &window);
    reset->setAccessibleName("Reset Qt fixture status");
    layout->addWidget(reset);
    QObject::connect(reset, &QPushButton::clicked, status, [status]() {
        status->setText(kStatusInitial);
        status->setAccessibleName(kStatusInitial);
    });

    auto *wrap = new QCheckBox("Wrap", &window);
    layout->addWidget(wrap);
    QObject::connect(wrap, &QCheckBox::toggled, status, [status](bool checked) {
        status->setText(checked ? "wrap on" : "wrap off");
        status->setAccessibleName(status->text());
    });

    window.show();
    window.raise();
    window.activateWindow();
    typeEntry->setFocus(Qt::OtherFocusReason);
    QTextStream(stdout) << "READY\n" << Qt::flush;
    return application.exec();
}
