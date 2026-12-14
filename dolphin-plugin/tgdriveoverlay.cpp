// Dolphin overlay icons for TG Drive: a green check on files already on Telegram, an orange sync arrow on
// files (and folders holding files) still waiting to upload.
//
// The drive answers the extended attribute "user.tgdrive.state" with "uploaded" or "pending"
// (src/fs.rs). The mount writes ~/.cache/tg-drive/status.json within 2 s of any change; when it
// changes, the items Dolphin asked about are checked again and the changed ones are redrawn.

#include <KOverlayIconPlugin>

#include <QDir>
#include <QFile>
#include <QFileSystemWatcher>
#include <QHash>
#include <QJsonDocument>
#include <QJsonObject>
#include <QStandardPaths>
#include <QTimer>
#include <QUrl>

#include <sys/xattr.h>

class TgDriveOverlay : public KOverlayIconPlugin
{
    Q_OBJECT
    // Dolphin loads overlay plugins with QPluginLoader and casts the instance to
    // KOverlayIconPlugin, so this is a plain Qt plugin (no KPluginFactory).
    Q_PLUGIN_METADATA(IID "org.kde.overlayicon.tgdrive" FILE "tgdriveoverlay.json")
public:
    explicit TgDriveOverlay(QObject *parent = nullptr)
        : KOverlayIconPlugin(parent)
    {
        m_cacheDir = QStandardPaths::writableLocation(QStandardPaths::GenericCacheLocation) + QStringLiteral("/tg-drive");
        m_statusFile = m_cacheDir + QStringLiteral("/status.json");
        QDir().mkpath(m_cacheDir);
        // status.json is replaced by a rename, so watch the folder too
        m_watcher.addPath(m_cacheDir);
        m_watcher.addPath(m_statusFile);
        connect(&m_watcher, &QFileSystemWatcher::directoryChanged, &m_debounce, qOverload<>(&QTimer::start));
        connect(&m_watcher, &QFileSystemWatcher::fileChanged, &m_debounce, qOverload<>(&QTimer::start));
        m_debounce.setSingleShot(true);
        m_debounce.setInterval(300);
        connect(&m_debounce, &QTimer::timeout, this, &TgDriveOverlay::refresh);
        readMountDir();
    }

    QStringList getOverlays(const QUrl &url) override
    {
        if (!url.isLocalFile() || m_mount.isEmpty()) {
            return {};
        }
        const QString path = url.toLocalFile();
        if (path != m_mount && !path.startsWith(m_mount + QLatin1Char('/'))) {
            return {};
        }
        const QString st = state(path);
        if (st.isEmpty()) {
            m_seen.remove(url);
            return {};
        }
        if (m_seen.size() > 50000) {
            m_seen.clear();
        }
        m_seen.insert(url, st);
        return icons(st);
    }

private:
    static QString state(const QString &path)
    {
        char buf[32];
        const QByteArray p = QFile::encodeName(path);
        const ssize_t n = getxattr(p.constData(), "user.tgdrive.state", buf, sizeof buf);
        return n > 0 ? QString::fromLatin1(buf, int(n)) : QString();
    }

    static QStringList icons(const QString &state)
    {
        if (state == QLatin1String("pending")) {
            return {QStringLiteral("vcs-update-required")};
        }
        if (state == QLatin1String("uploaded")) {
            return {QStringLiteral("emblem-success")};
        }
        return {};
    }

    void readMountDir()
    {
        QFile f(m_statusFile);
        QString dir;
        if (f.open(QIODevice::ReadOnly)) {
            dir = QJsonDocument::fromJson(f.readAll()).object().value(QStringLiteral("dir")).toString();
        }
        while (dir.size() > 1 && dir.endsWith(QLatin1Char('/'))) {
            dir.chop(1);
        }
        m_mount = dir;
    }

    void refresh()
    {
        if (!m_watcher.files().contains(m_statusFile) && QFile::exists(m_statusFile)) {
            m_watcher.addPath(m_statusFile);
        }
        readMountDir();
        for (auto it = m_seen.begin(); it != m_seen.end();) {
            const QString now = m_mount.isEmpty() ? QString() : state(it.key().toLocalFile());
            if (now != it.value()) {
                Q_EMIT overlaysChanged(it.key(), icons(now));
            }
            if (now.isEmpty()) {
                it = m_seen.erase(it);
            } else {
                it.value() = now;
                ++it;
            }
        }
    }

    QString m_cacheDir;
    QString m_statusFile;
    QString m_mount;
    QHash<QUrl, QString> m_seen; // items Dolphin asked about -> their last state
    QFileSystemWatcher m_watcher;
    QTimer m_debounce;
};

#include "tgdriveoverlay.moc"
