#include "ariasurface.h"

#include <QtCore/QDateTime>
#include <QtCore/QFile>
#include <QtCore/QRunnable>
#include <QtCore/QTextStream>
#include <QtGui/QGuiApplication>
#include <QtQuick/QQuickWindow>
#include <QtQuick/QSGRendererInterface>
#include <QtQuick/QSGSimpleRectNode>
#include <QtQuick/QSGSimpleTextureNode>
#include <QtQuick/QSGTexture>
#include <QtQuick/qsgtexture_platform.h>

#include <cerrno>
#include <cstring>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

namespace {

// 与 src/kde.rs 保持一致
constexpr quint32 kMagic = 0x41495241; // "ARIA" little-endian
constexpr quint32 kVersion = 3;
constexpr quint32 kFormatBgra8 = 0;
constexpr quint32 kFormatDmabuf = 1;
constexpr qsizetype kHeaderReserve = 4096;
constexpr qsizetype kMaxW = 2560;
constexpr qsizetype kMaxH = 1440;
constexpr qsizetype kMaxStride = kMaxW * 4;
constexpr qsizetype kMaxFrame = kMaxStride * kMaxH;
// 三缓冲(与 src/kde.rs 的 SLOTS 一致)
constexpr qsizetype kSlots = 3;
constexpr qsizetype kShmLen = kHeaderReserve + kMaxFrame * kSlots;

// 自适应兜底轮询间隔:
// - 播放中由 frameSwapped 跟随 KWin VSync 唤醒,兜底定时器仅在未触发交换时补位;
// - 空闲/暂停(>500ms 无新帧)降到 50ms,大幅减少 plasmashell 主线程唤醒;
// - 未连上共享内存时 1000ms 重试。
constexpr int kActiveBackupMs = 8;
constexpr int kIdlePollMs = 50;
constexpr int kDetachPollMs = 1000;
constexpr qint64 kIdleThresholdMs = 500;

struct AriaHeader {
    quint32 magic;
    quint32 version;
    quint32 width;
    quint32 height;
    quint32 stride;
    quint32 format;
    quint64 seq;
    quint64 bytes;
};
static_assert(sizeof(AriaHeader) == 40, "header layout must match Rust");

QString shmPath()
{
    return QStringLiteral("/dev/shm/aria-wallpaper-%1.shm").arg(::getuid());
}

QString dmabufSocketPath()
{
    const QByteArray dir = qgetenv("XDG_RUNTIME_DIR");
    if (!dir.isEmpty()) {
        return QString::fromLocal8Bit(dir) + QStringLiteral("/aria-wallpaper-dmabuf.sock");
    }
    return QStringLiteral("/tmp/aria-wallpaper-dmabuf.sock");
}

} // namespace

AriaSurface::AriaSurface(QQuickItem *parent)
    : QQuickItem(parent)
{
    setFlag(ItemHasContents, true);
    m_timer.setInterval(kIdlePollMs);
    m_timer.setTimerType(Qt::CoarseTimer);
    connect(&m_timer, &QTimer::timeout, this, &AriaSurface::tick);
    connect(this, &QQuickItem::windowChanged, this, &AriaSurface::onWindowChanged);
    connect(this, &QQuickItem::visibleChanged, this, &AriaSurface::onVisibleChanged);
}

AriaSurface::~AriaSurface()
{
    disconnect(m_frameSwappedConn);
    disconnect(m_sgInvalidatedConn);
    dropDmabuf();
    detach();
}

void AriaSurface::componentComplete()
{
    QQuickItem::componentComplete();
    onWindowChanged(window());
    const bool ok = attach();
    debugLog(QStringLiteral("complete attach=%1 mapLen=%2").arg(ok).arg(m_mapLen));
    m_lastAttachTry = QDateTime::currentMSecsSinceEpoch();
    setTimerInterval(ok ? kActiveBackupMs : kDetachPollMs);
    if (isVisible()) {
        m_timer.start();
    }
}

void AriaSurface::onWindowChanged(QQuickWindow *win)
{
    disconnect(m_frameSwappedConn);
    disconnect(m_sgInvalidatedConn);
    if (!win) {
        return;
    }
    // 跟着 KWin VSync 节拍检查新帧,消除 4ms 定时轮询相位抖动与无谓唤醒
    m_frameSwappedConn = connect(
        win, &QQuickWindow::frameSwapped, this, &AriaSurface::onFrameSwapped, Qt::QueuedConnection);
    m_sgInvalidatedConn = connect(
        win,
        &QQuickWindow::sceneGraphInvalidated,
        this,
        &AriaSurface::releaseGlResources,
        Qt::DirectConnection);
}

void AriaSurface::onFrameSwapped()
{
    if (!isVisible()) {
        return;
    }
    tick();
}

void AriaSurface::onVisibleChanged()
{
    if (isVisible()) {
        if (!m_timer.isActive()) {
            m_timer.start();
        }
        tick();
    } else {
        m_timer.stop();
    }
}

void AriaSurface::setTimerInterval(int ms)
{
    if (m_timer.interval() == ms) {
        return;
    }
    m_timer.setTimerType(ms <= kActiveBackupMs ? Qt::PreciseTimer : Qt::CoarseTimer);
    m_timer.setInterval(ms);
}

void AriaSurface::releaseResources()
{
    // 把待回收的 GL/QSG 句柄按值转移给渲染线程任务,避免 AriaSurface 析构后悬空 this
    QVector<GLuint> texToDel = m_retiredTex;
    QVector<QSGTexture *> qsgToDel = m_retiredQsg;
    m_retiredTex.clear();
    m_retiredQsg.clear();
    for (auto &s : m_slots) {
        if (s.qsg) {
            qsgToDel.append(s.qsg);
            s.qsg = nullptr;
        }
        if (s.tex) {
            texToDel.append(s.tex);
            s.tex = 0;
        }
    }
    QVector<GLuint> fboToDel;
    for (int i = 0; i < 2; ++i) {
        if (m_outQsg[i]) {
            qsgToDel.append(m_outQsg[i]);
            m_outQsg[i] = nullptr;
        }
        if (m_outFbo[i]) {
            fboToDel.append(m_outFbo[i]);
            m_outFbo[i] = 0;
        }
        if (m_outTex[i]) {
            texToDel.append(m_outTex[i]);
            m_outTex[i] = 0;
        }
    }
    const GLuint vbo = m_outVbo;
    const GLuint prog = m_outProg;
    m_outVbo = 0;
    m_outProg = 0;
    m_outSize = QSize();
    m_outHasFrame = false;

    if (texToDel.isEmpty() && qsgToDel.isEmpty() && fboToDel.isEmpty() && !vbo && !prog) {
        return;
    }
    if (QQuickWindow *win = window()) {
        win->scheduleRenderJob(
            QRunnable::create([texToDel, qsgToDel, fboToDel, vbo, prog]() {
                for (QSGTexture *qsg : qsgToDel) {
                    delete qsg;
                }
                if (!fboToDel.isEmpty()) {
                    glDeleteFramebuffers(fboToDel.size(), fboToDel.constData());
                }
                if (!texToDel.isEmpty()) {
                    glDeleteTextures(texToDel.size(), texToDel.constData());
                }
                if (vbo) {
                    GLuint v = vbo;
                    glDeleteBuffers(1, &v);
                }
                if (prog) {
                    glDeleteProgram(prog);
                }
            }),
            QQuickWindow::BeforeSynchronizingStage);
    }
}

bool AriaSurface::attach()
{
    detach();
    const QByteArray path = shmPath().toLocal8Bit();
    const int fd = ::open(path.constData(), O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return false;
    }
    struct stat st {};
    if (::fstat(fd, &st) != 0 || st.st_size < kHeaderReserve) {
        ::close(fd);
        return false;
    }
    const qsizetype len = qMin<qsizetype>(st.st_size, kShmLen);
    void *map = ::mmap(nullptr, len, PROT_READ, MAP_SHARED, fd, 0);
    if (map == MAP_FAILED) {
        ::close(fd);
        return false;
    }
    m_fd = fd;
    m_map = static_cast<uchar *>(map);
    m_mapLen = len;
    m_lastSeq = 0;
    return true;
}

void AriaSurface::detach()
{
    if (m_map) {
        ::munmap(m_map, m_mapLen);
        m_map = nullptr;
    }
    if (m_fd >= 0) {
        ::close(m_fd);
        m_fd = -1;
    }
    m_mapLen = 0;
}

bool AriaSurface::connectDmabuf()
{
    dropDmabuf();
    const QByteArray path = dmabufSocketPath().toLocal8Bit();
    const int sock = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (sock < 0) {
        return false;
    }
    struct timeval tv { 1, 0 };
    ::setsockopt(sock, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    struct sockaddr_un addr {};
    addr.sun_family = AF_UNIX;
    std::strncpy(addr.sun_path, path.constData(), sizeof(addr.sun_path) - 1);
    if (::connect(sock, reinterpret_cast<struct sockaddr *>(&addr), sizeof addr) != 0) {
        debugLog(QStringLiteral("dmabuf: connect %1 失败 errno=%2")
                     .arg(QString::fromLocal8Bit(path))
                     .arg(errno));
        ::close(sock);
        return false;
    }

    char buf[128] = {};
    char cmsgbuf[CMSG_SPACE(sizeof(int) * 8)] = {};
    struct iovec iov { buf, sizeof buf };
    struct msghdr msg {};
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsgbuf;
    msg.msg_controllen = sizeof cmsgbuf;
    const ssize_t n = ::recvmsg(sock, &msg, 0);
    ::close(sock);
    if (n < 44) {
        debugLog(QStringLiteral("dmabuf: recvmsg n=%1").arg(qint64(n)));
        return false;
    }
    quint32 v[8] = {};
    quint64 modifier = 0;
    std::memcpy(v, buf, 32);
    std::memcpy(&modifier, buf + 32, 8);
    if (v[0] != kMagic || v[1] != 1) {
        debugLog(QStringLiteral("dmabuf: handshake magic=%1 ver=%2").arg(v[0]).arg(v[1]));
        return false;
    }
    const quint32 width = v[2];
    const quint32 height = v[3];
    const quint32 nslots = v[4]; // 注意:slots 是 Qt 关键字宏
    const quint32 fourcc = v[5];
    const quint32 stride = v[6];
    const quint32 offset = v[7];
    if (width == 0 || height == 0 || nslots == 0 || nslots > 8) {
        return false;
    }

    QVector<int> fds;
    for (struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg); cmsg; cmsg = CMSG_NXTHDR(&msg, cmsg)) {
        if (cmsg->cmsg_level == SOL_SOCKET && cmsg->cmsg_type == SCM_RIGHTS) {
            const int count = int((cmsg->cmsg_len - CMSG_LEN(0)) / sizeof(int));
            const int *data = reinterpret_cast<const int *>(CMSG_DATA(cmsg));
            for (int i = 0; i < count; ++i) {
                fds.append(data[i]);
            }
        }
    }
    if (fds.size() < int(nslots)) {
        debugLog(QStringLiteral("dmabuf: fd 数量 %1 < %2").arg(fds.size()).arg(nslots));
        for (int fd : fds) {
            ::close(fd);
        }
        return false;
    }
    m_slots.clear();
    m_slots.resize(int(nslots));
    for (int i = 0; i < int(nslots); ++i) {
        m_slots[i].fd = fds[i];
        m_slots[i].stride = stride;
        m_slots[i].offset = offset;
        m_slots[i].modifier = modifier;
    }
    m_dmabufW = width;
    m_dmabufH = height;
    m_fourcc = fourcc;
    m_slot = 0;
    m_lastSeq = 0;
    m_dmabuf = true;
    m_outHasFrame = false;
    debugLog(QStringLiteral("dmabuf handshake %1x%2 slots=%3").arg(width).arg(height).arg(nslots));
    return true;
}

void AriaSurface::dropDmabuf()
{
    for (auto &s : m_slots) {
        if (s.fd >= 0) {
            ::close(s.fd);
            s.fd = -1;
        }
        // GL 纹理与 QSGTexture 必须在渲染线程销毁,先挂入回收队列
        if (s.qsg) {
            m_retiredQsg.append(s.qsg);
            s.qsg = nullptr;
        }
        if (s.tex) {
            m_retiredTex.append(s.tex);
            s.tex = 0;
        }
    }
    m_slots.clear();
    m_dmabuf = false;
    m_outHasFrame = false;
}

void AriaSurface::flushRetiredGl()
{
    for (QSGTexture *qsg : m_retiredQsg) {
        delete qsg;
    }
    m_retiredQsg.clear();
    if (!m_retiredTex.isEmpty()) {
        glDeleteTextures(m_retiredTex.size(), m_retiredTex.constData());
        m_retiredTex.clear();
    }
}

void AriaSurface::releaseGlResources()
{
    flushRetiredGl();
    for (auto &s : m_slots) {
        if (s.qsg) {
            delete s.qsg;
            s.qsg = nullptr;
        }
        if (s.tex) {
            GLuint t = s.tex;
            glDeleteTextures(1, &t);
            s.tex = 0;
        }
    }
    for (int i = 0; i < 2; ++i) {
        if (m_outQsg[i]) {
            delete m_outQsg[i];
            m_outQsg[i] = nullptr;
        }
        if (m_outFbo[i]) {
            GLuint f = m_outFbo[i];
            glDeleteFramebuffers(1, &f);
            m_outFbo[i] = 0;
        }
        if (m_outTex[i]) {
            GLuint t = m_outTex[i];
            glDeleteTextures(1, &t);
            m_outTex[i] = 0;
        }
    }
    if (m_outVbo) {
        GLuint v = m_outVbo;
        glDeleteBuffers(1, &v);
        m_outVbo = 0;
    }
    if (m_outProg) {
        glDeleteProgram(m_outProg);
        m_outProg = 0;
    }
    m_outSize = QSize();
    m_outHasFrame = false;
}

bool AriaSurface::ensureSlotImported(int idx)
{
    if (idx < 0 || idx >= m_slots.size() || !window()) {
        return false;
    }
    DmabufSlot &s = m_slots[idx];
    if (s.tex) {
        return true;
    }
    if (window()->rendererInterface()->graphicsApi() != QSGRendererInterface::OpenGL) {
        debugLog(QStringLiteral("dmabuf: 当前不是 OpenGL RHI,无法导入"));
        return false;
    }
    static PFNEGLCREATEIMAGEKHRPROC createImage = nullptr;
    static PFNEGLDESTROYIMAGEKHRPROC destroyImage = nullptr;
    static PFNGLEGLIMAGETARGETTEXTURE2DOESPROC targetTexture = nullptr;
    if (!createImage) {
        createImage = reinterpret_cast<PFNEGLCREATEIMAGEKHRPROC>(eglGetProcAddress("eglCreateImageKHR"));
        destroyImage = reinterpret_cast<PFNEGLDESTROYIMAGEKHRPROC>(eglGetProcAddress("eglDestroyImageKHR"));
        targetTexture = reinterpret_cast<PFNGLEGLIMAGETARGETTEXTURE2DOESPROC>(
            eglGetProcAddress("glEGLImageTargetTexture2DOES"));
    }
    EGLDisplay dpy = eglGetCurrentDisplay();
    if (!createImage || !targetTexture || dpy == EGL_NO_DISPLAY) {
        debugLog(QStringLiteral("dmabuf: EGL 入口缺失"));
        return false;
    }
    const EGLint attrs[] = {
        EGL_WIDTH, EGLint(m_dmabufW),
        EGL_HEIGHT, EGLint(m_dmabufH),
        EGL_LINUX_DRM_FOURCC_EXT, EGLint(m_fourcc),
        EGL_DMA_BUF_PLANE0_FD_EXT, s.fd,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT, EGLint(s.offset),
        EGL_DMA_BUF_PLANE0_PITCH_EXT, EGLint(s.stride),
        EGL_NONE,
    };
    EGLImageKHR image = createImage(dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, nullptr, attrs);
    if (image == EGL_NO_IMAGE_KHR) {
        debugLog(QStringLiteral("dmabuf: eglCreateImage 失败 0x%1").arg(int(eglGetError()), 0, 16));
        return false;
    }

    GLuint tex = 0;
    glGenTextures(1, &tex);
    // 先试 GL_TEXTURE_2D(Mesa/AMD/Intel 可直接交给 QSG 零 blit 采样);
    // NVIDIA 私有驱动对 dmabuf 仅支持 GL_TEXTURE_EXTERNAL_OES,失败再自动回落。
    glGetError();
    glBindTexture(GL_TEXTURE_2D, tex);
    targetTexture(GL_TEXTURE_2D, image);
    if (glGetError() == GL_NO_ERROR) {
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        glBindTexture(GL_TEXTURE_2D, 0);
        s.external = false;
    } else {
        glBindTexture(GL_TEXTURE_2D, 0);
        glDeleteTextures(1, &tex);
        glGenTextures(1, &tex);
        glBindTexture(GL_TEXTURE_EXTERNAL_OES, tex);
        targetTexture(GL_TEXTURE_EXTERNAL_OES, image);
        const GLenum err = glGetError();
        if (err == GL_NO_ERROR) {
            glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            glBindTexture(GL_TEXTURE_EXTERNAL_OES, 0);
            s.external = true;
        } else {
            glBindTexture(GL_TEXTURE_EXTERNAL_OES, 0);
            glDeleteTextures(1, &tex);
            if (destroyImage) {
                destroyImage(dpy, image);
            }
            debugLog(QStringLiteral("dmabuf: 纹理导入失败 0x%1").arg(int(err), 0, 16));
            return false;
        }
    }
    // 绑定到纹理后即可释放 EGLImage 句柄(底层内存由 GL 纹理继续引用)
    if (destroyImage) {
        destroyImage(dpy, image);
    }
    s.tex = tex;
    if (!s.external) {
        s.qsg = QNativeInterface::QSGOpenGLTexture::fromNative(
            s.tex, window(), QSize(int(m_dmabufW), int(m_dmabufH)), QQuickWindow::TextureIsOpaque);
    }
    debugLog(QStringLiteral("dmabuf: slot=%1 tex=%2 external=%3").arg(idx).arg(tex).arg(s.external));
    return true;
}

bool AriaSurface::ensureOutputTargets()
{
    const QSize size{ int(m_dmabufW), int(m_dmabufH) };
    if (m_outTex[0] && m_outTex[1] && m_outSize == size) {
        return true;
    }
    if (!window()) {
        return false;
    }

    // 尺寸变更时重建两套输出纹理/FBO,保留已编译的着色器与 VBO
    for (int i = 0; i < 2; ++i) {
        if (m_outQsg[i]) {
            delete m_outQsg[i];
            m_outQsg[i] = nullptr;
        }
        if (m_outFbo[i]) {
            GLuint f = m_outFbo[i];
            glDeleteFramebuffers(1, &f);
            m_outFbo[i] = 0;
        }
        if (m_outTex[i]) {
            GLuint t = m_outTex[i];
            glDeleteTextures(1, &t);
            m_outTex[i] = 0;
        }
    }

    if (!m_outProg) {
        static const char *vs =
            "attribute vec2 aPos; attribute vec2 aUv; varying vec2 vUv;\n"
            "void main(){ gl_Position = vec4(aPos, 0.0, 1.0); vUv = aUv; }\n";
        static const char *fs =
            "#extension GL_OES_EGL_image_external : require\n"
            "precision mediump float; varying vec2 vUv; uniform samplerExternalOES uTex;\n"
            "void main(){ gl_FragColor = texture2D(uTex, vUv); }\n";
        auto compile = [](GLenum type, const char *src) -> GLuint {
            GLuint sh = glCreateShader(type);
            glShaderSource(sh, 1, &src, nullptr);
            glCompileShader(sh);
            GLint ok = 0;
            glGetShaderiv(sh, GL_COMPILE_STATUS, &ok);
            if (!ok) {
                glDeleteShader(sh);
                return 0;
            }
            return sh;
        };
        const GLuint v = compile(GL_VERTEX_SHADER, vs);
        const GLuint f = compile(GL_FRAGMENT_SHADER, fs);
        if (!v || !f) {
            if (v) glDeleteShader(v);
            if (f) glDeleteShader(f);
            debugLog(QStringLiteral("dmabuf: 着色器编译失败"));
            return false;
        }
        m_outProg = glCreateProgram();
        glAttachShader(m_outProg, v);
        glAttachShader(m_outProg, f);
        glLinkProgram(m_outProg);
        glDeleteShader(v);
        glDeleteShader(f);
        GLint linked = 0;
        glGetProgramiv(m_outProg, GL_LINK_STATUS, &linked);
        if (!linked) {
            glDeleteProgram(m_outProg);
            m_outProg = 0;
            debugLog(QStringLiteral("dmabuf: 着色器链接失败"));
            return false;
        }
        m_attrPos = glGetAttribLocation(m_outProg, "aPos");
        m_attrUv = glGetAttribLocation(m_outProg, "aUv");
        m_uniformTex = glGetUniformLocation(m_outProg, "uTex");
        GLint prevProg = 0;
        glGetIntegerv(GL_CURRENT_PROGRAM, &prevProg);
        glUseProgram(m_outProg);
        glUniform1i(m_uniformTex, 0);
        glUseProgram(GLuint(prevProg));
    }

    if (!m_outVbo) {
        // dmabuf 第 0 行是画面顶部,GL 纹理 t=0 对应第 0 行;Qt 场景图把 item
        // 顶部映射到 t=0,所以 FBO 底边(y=-1)采 t=0,顶边采 t=1,画面才正。
        static const float verts[] = {
            -1.f, -1.f, 0.f, 0.f,
             1.f, -1.f, 1.f, 0.f,
            -1.f,  1.f, 0.f, 1.f,
             1.f,  1.f, 1.f, 1.f,
        };
        GLint prevBuf = 0;
        glGetIntegerv(GL_ARRAY_BUFFER_BINDING, &prevBuf);
        glGenBuffers(1, &m_outVbo);
        glBindBuffer(GL_ARRAY_BUFFER, m_outVbo);
        glBufferData(GL_ARRAY_BUFFER, sizeof verts, verts, GL_STATIC_DRAW);
        glBindBuffer(GL_ARRAY_BUFFER, GLuint(prevBuf));
    }

    GLint prevFbo = 0, prevTex = 0;
    glGetIntegerv(GL_FRAMEBUFFER_BINDING, &prevFbo);
    glGetIntegerv(GL_TEXTURE_BINDING_2D, &prevTex);
    for (int i = 0; i < 2; ++i) {
        glGenTextures(1, &m_outTex[i]);
        glBindTexture(GL_TEXTURE_2D, m_outTex[i]);
        glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, size.width(), size.height(), 0, GL_RGBA,
                     GL_UNSIGNED_BYTE, nullptr);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        glGenFramebuffers(1, &m_outFbo[i]);
        glBindFramebuffer(GL_FRAMEBUFFER, m_outFbo[i]);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, m_outTex[i], 0);
        const GLenum status = glCheckFramebufferStatus(GL_FRAMEBUFFER);
        if (status != GL_FRAMEBUFFER_COMPLETE) {
            glBindFramebuffer(GL_FRAMEBUFFER, GLuint(prevFbo));
            glBindTexture(GL_TEXTURE_2D, GLuint(prevTex));
            debugLog(QStringLiteral("dmabuf: FBO[%1] 不完整 0x%2").arg(i).arg(int(status), 0, 16));
            return false;
        }
        m_outQsg[i] = QNativeInterface::QSGOpenGLTexture::fromNative(
            m_outTex[i], window(), size, QQuickWindow::TextureIsOpaque);
    }
    glBindFramebuffer(GL_FRAMEBUFFER, GLuint(prevFbo));
    glBindTexture(GL_TEXTURE_2D, GLuint(prevTex));

    m_outSize = size;
    m_outIdx = 0;
    m_outHasFrame = false;
    debugLog(QStringLiteral("dmabuf: 双缓冲输出纹理 %1x%2 prog=%3")
                 .arg(size.width())
                 .arg(size.height())
                 .arg(m_outProg));
    return m_outQsg[0] != nullptr && m_outQsg[1] != nullptr;
}

bool AriaSurface::blitToOutput(int slotIdx, int outIdx)
{
    if (!ensureOutputTargets()) {
        return false;
    }
    GLint prevFbo = 0, prevProg = 0, prevTex = 0, prevActive = 0, prevBuf = 0, prevVp[4] = {};
    GLboolean prevBlend = glIsEnabled(GL_BLEND);
    GLboolean prevDepth = glIsEnabled(GL_DEPTH_TEST);
    GLboolean prevScissor = glIsEnabled(GL_SCISSOR_TEST);
    GLboolean prevCull = glIsEnabled(GL_CULL_FACE);
    GLint prevExtTex = 0;
    glGetIntegerv(GL_FRAMEBUFFER_BINDING, &prevFbo);
    glGetIntegerv(GL_CURRENT_PROGRAM, &prevProg);
    glGetIntegerv(GL_TEXTURE_BINDING_2D, &prevTex);
    glGetIntegerv(GL_ACTIVE_TEXTURE, &prevActive);
    glGetIntegerv(GL_ARRAY_BUFFER_BINDING, &prevBuf);
    glGetIntegerv(GL_VIEWPORT, prevVp);
    glGetIntegerv(GL_TEXTURE_BINDING_EXTERNAL_OES, &prevExtTex);

    glBindFramebuffer(GL_FRAMEBUFFER, m_outFbo[outIdx]);
    glViewport(0, 0, m_outSize.width(), m_outSize.height());
    glUseProgram(m_outProg);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_EXTERNAL_OES, m_slots[slotIdx].tex);
    glBindBuffer(GL_ARRAY_BUFFER, m_outVbo);
    glEnableVertexAttribArray(GLuint(m_attrPos));
    glVertexAttribPointer(GLuint(m_attrPos), 2, GL_FLOAT, GL_FALSE, 16, static_cast<void *>(nullptr));
    glEnableVertexAttribArray(GLuint(m_attrUv));
    glVertexAttribPointer(GLuint(m_attrUv), 2, GL_FLOAT, GL_FALSE, 16, reinterpret_cast<void *>(8));
    glDisable(GL_BLEND);
    glDisable(GL_DEPTH_TEST);
    glDisable(GL_SCISSOR_TEST);
    glDisable(GL_CULL_FACE);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glDisableVertexAttribArray(GLuint(m_attrPos));
    glDisableVertexAttribArray(GLuint(m_attrUv));

    glBindFramebuffer(GL_FRAMEBUFFER, GLuint(prevFbo));
    glViewport(prevVp[0], prevVp[1], prevVp[2], prevVp[3]);
    glUseProgram(GLuint(prevProg));
    glBindBuffer(GL_ARRAY_BUFFER, GLuint(prevBuf));
    glActiveTexture(GLuint(prevActive));
    glBindTexture(GL_TEXTURE_EXTERNAL_OES, GLuint(prevExtTex));
    glBindTexture(GL_TEXTURE_2D, GLuint(prevTex));
    if (prevBlend) glEnable(GL_BLEND); else glDisable(GL_BLEND);
    if (prevDepth) glEnable(GL_DEPTH_TEST); else glDisable(GL_DEPTH_TEST);
    if (prevScissor) glEnable(GL_SCISSOR_TEST); else glDisable(GL_SCISSOR_TEST);
    if (prevCull) glEnable(GL_CULL_FACE); else glDisable(GL_CULL_FACE);
    return true;
}

void AriaSurface::tick()
{
    const qint64 now = QDateTime::currentMSecsSinceEpoch();
    if (!m_map) {
        // 渲染进程可能后启动:每秒重试一次
        setTimerInterval(kDetachPollMs);
        if (now - m_lastAttachTry < 1000) {
            return;
        }
        m_lastAttachTry = now;
        const bool ok = attach();
        debugLog(QStringLiteral("retry attach=%1 mapLen=%2").arg(ok).arg(m_mapLen));
        if (!ok) {
            return;
        }
    }
    auto *h = reinterpret_cast<AriaHeader *>(m_map);
    if (h->magic != kMagic || h->version != kVersion) {
        debugLog(QStringLiteral("bad header magic=%1 version=%2").arg(h->magic).arg(h->version));
        return;
    }

    if (h->format == kFormatDmabuf) {
        if (!m_dmabuf) {
            setTimerInterval(kIdlePollMs);
            if (now - m_lastDmabufTry < 1000) {
                return;
            }
            m_lastDmabufTry = now;
            connectDmabuf();
            return;
        }
        if (h->width != m_dmabufW || h->height != m_dmabufH) {
            dropDmabuf();
            return;
        }
        const quint64 seq = __atomic_load_n(&h->seq, __ATOMIC_ACQUIRE);
        if (seq == 0 || seq == m_lastSeq) {
            if (now - m_lastFrameMs >= kIdleThresholdMs) {
                setTimerInterval(kIdlePollMs);
            }
            return;
        }
        if (seq < m_lastSeq) {
            // 渲染进程重启(序号归零):重新握手拿新 fd
            dropDmabuf();
            return;
        }
        m_lastSeq = seq;
        m_lastFrameMs = now;
        m_slot = int((seq - 1) % quint64(m_slots.size()));
        m_dirty = true;
        // 收到新帧即重启兜底定时器:流畅 VSync 期间由 frameSwapped 驱动,定时器几乎不触发
        setTimerInterval(kActiveBackupMs);
        m_timer.start();
        update();
        debugLog(QStringLiteral("dmabuf seq=%1 slot=%2").arg(seq).arg(m_slot));
        return;
    }

    if (m_dmabuf) {
        dropDmabuf();
    }
    const quint32 w = h->width;
    const quint32 hgt = h->height;
    const quint32 stride = h->stride;
    const quint64 bytes = h->bytes;
    if (w == 0 || hgt == 0 || w > kMaxW || hgt > kMaxH || stride < w * 4
        || stride > kMaxStride || bytes < quint64(stride) * hgt) {
        debugLog(QStringLiteral("bad frame %1x%2 stride=%3 bytes=%4").arg(w).arg(hgt).arg(stride).arg(bytes));
        return;
    }
    if (qsizetype(bytes) > m_mapLen - kHeaderReserve) {
        debugLog(QStringLiteral("frame too big bytes=%1 mapLen=%2").arg(bytes).arg(m_mapLen));
        return;
    }
    const quint64 seq = __atomic_load_n(&h->seq, __ATOMIC_ACQUIRE);
    if (seq == 0 || seq == m_lastSeq) {
        if (now - m_lastFrameMs >= kIdleThresholdMs) {
            setTimerInterval(kIdlePollMs);
        }
        return;
    }
    const qsizetype idx = qsizetype((seq - 1) % kSlots);
    const uchar *src = m_map + kHeaderReserve + idx * kMaxFrame;

    // BGRA 字节序 = 小端 ARGB32 的内存布局;取 RGB32(忽略恒为 255 的
    // alpha)让 Qt 走不透明上传路径,少一次 alpha 处理与格式转换。
    if (m_frame.width() != int(w) || m_frame.height() != int(hgt)
        || m_frame.format() != QImage::Format_RGB32) {
        m_frame = QImage(int(w), int(hgt), QImage::Format_RGB32);
    }
    const qsizetype dstStride = m_frame.bytesPerLine();
    if (dstStride == qsizetype(stride)) {
        std::memcpy(m_frame.bits(), src, qsizetype(stride) * hgt);
    } else {
        for (quint32 y = 0; y < hgt; ++y) {
            std::memcpy(m_frame.scanLine(int(y)), src + qsizetype(y) * stride, qsizetype(w) * 4);
        }
    }
    // 拷贝期间写者若又推进两帧,这一帧可能被覆盖:丢弃,下一拍再取。
    if (__atomic_load_n(&h->seq, __ATOMIC_ACQUIRE) != seq) {
        return;
    }
    m_lastSeq = seq;
    m_lastFrameMs = now;
    m_dirty = true;
    setTimerInterval(kActiveBackupMs);
    m_timer.start();
    update();
    debugLog(QStringLiteral("frame seq=%1 %2x%3").arg(seq).arg(w).arg(hgt));
}

void AriaSurface::debugLog(const QString &line)
{
    // 现场排障开关:存在 /tmp/aria-kde-debug 时才写(正常使用零 IO)。
    static const bool enabled = QFile::exists(QStringLiteral("/tmp/aria-kde-debug"));
    if (!enabled) {
        return;
    }
    QFile f(QStringLiteral("/tmp/aria-kde-frames.log"));
    if (f.open(QIODevice::Append | QIODevice::WriteOnly)) {
        QTextStream(&f) << QDateTime::currentDateTime().toString(Qt::ISODateWithMs) << ' '
                        << line << '\n';
    }
}

QSGNode *AriaSurface::updatePaintNode(QSGNode *old, UpdatePaintNodeData *)
{
    flushRetiredGl();

    if (!m_dmabuf && m_frame.isNull()) {
        delete old;
        return nullptr;
    }

    QSGNode *root = old;
    QSGSimpleRectNode *bg = nullptr;
    QSGSimpleTextureNode *tex = nullptr;
    if (!root) {
        root = new QSGNode;
        bg = new QSGSimpleRectNode;
        tex = new QSGSimpleTextureNode;
        bg->setColor(Qt::black);
        root->appendChildNode(bg);
        root->appendChildNode(tex);
    } else {
        bg = static_cast<QSGSimpleRectNode *>(root->firstChild());
        tex = static_cast<QSGSimpleTextureNode *>(bg->nextSibling());
    }

    const QRectF itemRect = boundingRect();
    bg->setRect(itemRect);

    QSize frameSize;
    if (m_dmabuf) {
        if (!ensureSlotImported(m_slot)) {
            tex->setRect(QRectF());
            return root;
        }
        const DmabufSlot &s = m_slots[m_slot];
        QSGTexture *slotTex = nullptr;
        if (s.external) {
            // 仅在新帧到达或尚未生成首帧输出时才执行 GPU blit,并写入后缓冲纹理
            // (ping-pong 双缓冲),避免覆盖 plasmashell 正在采样的纹理触发驱动停顿
            if (m_dirty || !m_outHasFrame || !m_outQsg[m_outIdx]) {
                const int nextIdx = m_outHasFrame ? (m_outIdx ^ 1) : 0;
                if (!blitToOutput(m_slot, nextIdx)) {
                    tex->setRect(QRectF());
                    return root;
                }
                m_outIdx = nextIdx;
                m_outHasFrame = true;
                m_dirty = false;
            }
            slotTex = m_outQsg[m_outIdx];
        } else {
            m_dirty = false;
            slotTex = s.qsg;
        }
        if (!slotTex) {
            tex->setRect(QRectF());
            return root;
        }
        tex->setOwnsTexture(false);
        tex->setTexture(slotTex);
        frameSize = QSize(int(m_dmabufW), int(m_dmabufH));
    } else if (window()) {
        // 仅在新帧到达或尚无纹理时重新上传,避免桌面 hover 重绘重复上传 1440p
        if (m_dirty || !tex->texture()) {
            tex->setOwnsTexture(true);
            tex->setTexture(window()->createTextureFromImage(m_frame, QQuickWindow::TextureIsOpaque));
            m_dirty = false;
        }
        frameSize = m_frame.size();
    }
    if (!frameSize.isValid()) {
        return root;
    }

    const qreal iw = frameSize.width();
    const qreal ih = frameSize.height();
    const qreal scale = qMin(itemRect.width() / iw, itemRect.height() / ih);
    const QSizeF size(iw * scale, ih * scale);
    tex->setRect(QRectF(itemRect.x() + (itemRect.width() - size.width()) / 2.0,
                        itemRect.y() + (itemRect.height() - size.height()) / 2.0,
                        size.width(),
                        size.height()));
    tex->setFiltering(QSGTexture::Linear);
    debugLog(QStringLiteral("paint %1x%2 dmabuf=%3").arg(int(iw)).arg(int(ih)).arg(m_dmabuf));
    return root;
}
