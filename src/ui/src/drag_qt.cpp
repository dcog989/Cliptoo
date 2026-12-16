#include <QApplication>
#include <QCoreApplication>
#include <QEvent>
#include <QMouseEvent>
#include <QObject>
#include <QPointingDevice>
#include <QScreen>
#include <QSet>
#include <QWindow>
#include <QWheelEvent>
#include <QWidget>

namespace {

// Keep the Preview window inside the screen's available area. It is sized from
// its content after the new clip is set, so clamp again on resize.
void clamp_preview(QWidget* child, QWidget* parent) {
    QScreen* screen = parent->screen();
    if (screen == nullptr) {
        return;
    }
    const QRect avail = screen->availableGeometry();
    const QPoint pos = child->pos();
    const QSize size = child->size();
    const int max_x = qMax(avail.left(), avail.right() - size.width() + 1);
    const int max_y = qMax(avail.top(), avail.bottom() - size.height() + 1);
    const QPoint clamped(qBound(avail.left(), pos.x(), max_x),
                         qBound(avail.top(), pos.y(), max_y));
    if (clamped != pos) {
        child->move(clamped);
    }
}

class PreviewClampFilter : public QObject {
public:
    PreviewClampFilter(QWidget* child, QWidget* parent)
        : QObject(child), child(child), parent(parent) {}

protected:
    bool eventFilter(QObject*, QEvent* event) override {
        if (event->type() == QEvent::Resize || event->type() == QEvent::Show) {
            clamp_preview(child, parent);
        }
        return false;
    }

private:
    QWidget* child;
    QWidget* parent;
};

class PreviewHoverFilter : public QObject {
public:
    PreviewHoverFilter(QWidget* widget, void (*callback)(bool))
        : QObject(widget), callback(callback) {}

protected:
    bool eventFilter(QObject*, QEvent* event) override {
        if (event->type() == QEvent::Enter) {
            callback(true);
        } else if (event->type() == QEvent::Leave) {
            callback(false);
        }
        return false;
    }

private:
    void (*callback)(bool);
};

} // namespace

// Available screen area in logical pixels relative to the window's top-left,
// so Slint popup coordinates can clamp to the monitor instead of the window.
extern "C" void cliptoo_available_screen_geometry(void* widget_ptr, int* left,
                                                   int* top, int* width,
                                                   int* height) {
    auto* widget = static_cast<QWidget*>(widget_ptr);
    QScreen* screen = widget != nullptr ? widget->screen() : nullptr;
    if (screen == nullptr) {
        *left = 0;
        *top = 0;
        *width = 0;
        *height = 0;
        return;
    }
    const QRect avail = screen->availableGeometry();
    const QPoint origin = widget->mapToGlobal(QPoint(0, 0));
    *left = avail.left() - origin.x();
    *top = avail.top() - origin.y();
    *width = avail.width();
    *height = avail.height();
}

// Parent Settings to the main window as a modal dialog. The transient parent
// keeps it above main when main is clicked, and WindowModal makes Qt block
// interactions with main until Settings closes. Called before the first show.
extern "C" void cliptoo_make_settings_dialog(void* dialog_ptr, void* parent_ptr) {
    auto* dialog = static_cast<QWidget*>(dialog_ptr);
    auto* parent = static_cast<QWidget*>(parent_ptr);
    dialog->setParent(parent, Qt::Dialog);
    dialog->setWindowModality(Qt::WindowModal);
}

// Slint applies window flags during show(), which recreates the Qt window and
// drops the transient parent set before show. Re-attach it so Wayland (where
// WindowStaysOnTopHint is not honoured) keeps Settings above main.
extern "C" void cliptoo_lock_settings_above(void* dialog_ptr, void* parent_ptr) {
    auto* dialog = static_cast<QWidget*>(dialog_ptr);
    auto* parent = static_cast<QWidget*>(parent_ptr);
    if (dialog == nullptr || parent == nullptr) {
        return;
    }
    if (QWindow* dialog_window = dialog->windowHandle()) {
        if (QWindow* parent_window = parent->windowHandle()) {
            dialog_window->setTransientParent(parent_window);
        }
    }
    dialog->raise();
    dialog->activateWindow();
}

// Anchor the one Preview window to the main window as a tool window (not a
// tooltip, which is always on top). It stays clickable and focusable (no mouse
// transparency or WindowDoesNotAcceptFocus), but showing it does not activate
// it; explicit opens and the Edit switch activate it from Rust.
extern "C" void cliptoo_make_preview_window(void* child_ptr, void* parent_ptr,
                                           void (*hover_callback)(bool)) {
    auto* child = static_cast<QWidget*>(child_ptr);
    auto* parent = static_cast<QWidget*>(parent_ptr);
    child->setParent(parent, Qt::Tool | Qt::FramelessWindowHint);
    child->setAttribute(Qt::WA_ShowWithoutActivating, true);
    child->installEventFilter(new PreviewClampFilter(child, parent));
    if (hover_callback != nullptr) {
        child->installEventFilter(new PreviewHoverFilter(child, hover_callback));
    }
}

extern "C" void cliptoo_clamp_preview(void* child_ptr, void* parent_ptr) {
    clamp_preview(static_cast<QWidget*>(child_ptr), static_cast<QWidget*>(parent_ptr));
}

// Raise and activate the window so the first click isn't consumed just
// focusing it (e.g. a toolbar button needing two clicks). On Wayland,
// activation is subject to the compositor's focus-stealing policy.
extern "C" void cliptoo_activate_window(void* widget_ptr) {
    auto* widget = static_cast<QWidget*>(widget_ptr);
    widget->raise();
    widget->activateWindow();
}

// Minimize for a paste that must not close to the tray: minimizing yields the
// keyboard focus to the target app while the window stays in the taskbar.
// Done on the widget because Slint's window properties are applied a frame
// later, and a minimized window produces no frames.
extern "C" void cliptoo_minimize_window(void* widget_ptr) {
    static_cast<QWidget*>(widget_ptr)->showMinimized();
}

// True while any of this application's top-level windows still holds OS
// activation. Qt tracks active-window state per process, so this is a single
// static query: it covers the main window, its PopupWindow menus, and the
// Settings/About/Preview child windows alike. The blur-detection poll uses it
// because an open popup steals the main window's keyboard focus, making item
// focus useless as a "still focused" signal while a menu is up.
extern "C" bool cliptoo_app_has_focus() {
    QWidget* active = QApplication::activeWindow();
    // isVisible() filters a stale pointer left pointing at a just-hidden
    // window during activation changes.
    return active != nullptr && active->isVisible();
}

namespace {

// Rewrites discrete mouse-wheel events so Slint's Qt backend uses the reliable
// angleDelta (120 units per 15-degree notch) instead of Wayland's pixelDelta,
// which is only a few pixels per notch and makes wheel scrolling crawl
// (i-slint-backend-qt prefers pixelDelta and only falls back to angleDelta when
// it's null). Touchpad gestures leave angleDelta null, so they keep their
// pixelDelta and stay 1:1.
class WheelDeltaFilter : public QObject {
public:
    explicit WheelDeltaFilter(QObject* parent) : QObject(parent) {}

protected:
    bool eventFilter(QObject* receiver, QEvent* event) override {
        if (event->type() != QEvent::Wheel) {
            return false;
        }
        auto* wheel = static_cast<QWheelEvent*>(event);
        if (wheel->pixelDelta().isNull() || wheel->angleDelta().isNull()) {
            return false;
        }
        // Re-dispatch a copy with pixelDelta cleared; the re-sent event passes
        // this filter again (pixelDelta now null) and reaches the widget.
        QWheelEvent normalized(wheel->position(), wheel->globalPosition(),
                               QPoint(), wheel->angleDelta(),
                               wheel->buttons(), wheel->modifiers(),
                               wheel->phase(), wheel->inverted(),
                               wheel->source(), wheel->pointingDevice());
        QCoreApplication::sendEvent(receiver, &normalized);
        return true;
    }
};

// A click that activates an inactive window can reach the app as a release
// with no press: the compositor consumes the press for its activation action,
// and Slint's Qt backend then drops the orphan release (its `isMouseButtonDown`
// guard). Replaying the missing press completes the pair, so the widget under
// the cursor handles the click instead of that click only focusing the window.
// Inert for every click that arrives whole.
class ActivationClickFilter : public QObject {
public:
    explicit ActivationClickFilter(QObject* parent) : QObject(parent) {}

protected:
    bool eventFilter(QObject* receiver, QEvent* event) override {
        switch (event->type()) {
        case QEvent::MouseButtonPress:
        case QEvent::MouseButtonDblClick:
            if (!replaying) {
                pressed.insert(receiver);
            }
            break;
        case QEvent::MouseButtonRelease: {
            auto* release = static_cast<QMouseEvent*>(event);
            // Only a real left-button release whose press never arrived.
            if (release->button() != Qt::LeftButton
                || release->source() != Qt::MouseEventNotSynthesized
                || pressed.remove(receiver)) {
                break;
            }
            replaying = true;
            QMouseEvent press(QEvent::MouseButtonPress, release->position(),
                              release->globalPosition(), Qt::LeftButton,
                              Qt::LeftButton, release->modifiers(),
                              release->pointingDevice());
            QCoreApplication::sendEvent(receiver, &press);
            replaying = false;
            break;
        }
        case QEvent::WindowDeactivate:
        case QEvent::UngrabMouse:
            // A press with no release leaves a stale entry that would make the
            // next orphan release look paired, so drop all of them here.
            pressed.clear();
            break;
        default:
            break;
        }
        return false;
    }

private:
    QSet<QObject*> pressed;
    bool replaying = false;
};

// Slint's TooltipArea hides only on a pointer-exit event. A click that opens a
// window, window deactivation, or hiding the parent suppresses that event, so
// the tooltip's Qt::ToolTip window (always above other windows) stays visible.
// On press, hide only the native tooltip windows: synthesizing a Leave on the
// whole window here would clear Slint's hover state before the click is
// delivered, hiding hover-dependent UI (such as row action overlays) under the
// pointer. On deactivation/hide, send the Leave so Slint resets hover too.
class TooltipDismissFilter : public QObject {
public:
    explicit TooltipDismissFilter(QObject* parent) : QObject(parent) {}

protected:
    bool eventFilter(QObject* receiver, QEvent* event) override {
        const QEvent::Type type = event->type();
        if (type == QEvent::MouseButtonPress) {
            const auto topLevels = QApplication::topLevelWidgets();
            for (QWidget* top : topLevels) {
                if (top->windowType() == Qt::ToolTip && top->isVisible()) {
                    top->hide();
                }
            }
            return false;
        }
        if (type != QEvent::WindowDeactivate && type != QEvent::Hide) {
            return false;
        }
        auto* widget = qobject_cast<QWidget*>(receiver);
        if (widget == nullptr || widget->windowType() == Qt::ToolTip) {
            return false;
        }
        QWidget* window = widget->window();
        if (window == nullptr) {
            return false;
        }
        QEvent leave(QEvent::Leave);
        QCoreApplication::sendEvent(window, &leave);
        return false;
    }
};

} // namespace

// Install the wheel-delta filter for the whole application. Called once from
// Rust after the first window exists (i.e. after the Qt backend has created
// qApp). See drag.rs normalize_wheel_delta.
extern "C" void cliptoo_normalize_wheel_delta() {
    if (qApp != nullptr) {
        qApp->installEventFilter(new WheelDeltaFilter(qApp));
    }
}

// Install the activation-click repair for the whole application. See
// drag.rs repair_activation_clicks and the filter's comment above.
extern "C" void cliptoo_repair_activation_clicks() {
    if (qApp != nullptr) {
        qApp->installEventFilter(new ActivationClickFilter(qApp));
    }
}

// Install the tooltip-dismiss filter for the whole application. See
// drag.rs install_tooltip_dismiss_filter and the filter's comment above.
extern "C" void cliptoo_install_tooltip_dismiss_filter() {
    if (qApp != nullptr) {
        qApp->installEventFilter(new TooltipDismissFilter(qApp));
    }
}
