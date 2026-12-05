// Aria 的 Plasma 壁纸控件:从共享内存取帧,或直接采样渲染进程导出的
// dmabuf(零拷贝)。
#pragma once

#include <QtCore/QMetaObject>
#include <QtCore/QTimer>
#include <QtCore/QVector>
#include <QtGui/QImage>
#include <QtQuick/QQuickItem>

class QQuickWindow;
class QSGTexture;

class AriaSurface : public QQuickItem
{
    Q_OBJECT

public:
    explicit AriaSurface(QQuickItem *parent = nullptr);
    ~AriaSurface() override;

protected:
    QSGNode *updatePaintNode(QSGNode *old, UpdatePaintNodeData *data) override;
    void componentComplete() override;
    void releaseResources() override;

private:
    void tick();
    void onWindowChanged(QQuickWindow *win);
    void onFrameSwapped();
    void onVisibleChanged();
    void setTimerInterval(int ms);
    bool attach();
    void detach();
    void debugLog(const QString &line);

    /// dmabuf 通道:连 socket 收 fd/几何,失败下次再试。
    bool connectDmabuf();
    void dropDmabuf();
    /// 在 render thread 上释放挂起销毁的 GL/QSG 资源。
    void flushRetiredGl();
    void releaseGlResources();
    /// 在 render thread 上确保槽位已导入成 GL 纹理。
    bool ensureSlotImported(int idx);

    struct DmabufSlot {
        int fd = -1;
        quint32 stride = 0;
        quint32 offset = 0;
        quint64 modifier = 0;
        unsigned int tex = 0;   // GLuint(EGLImage 导入的纹理)
        bool external = false;  // true: GL_TEXTURE_EXTERNAL_OES(NVIDIA 只能绑这个)
        QSGTexture *qsg = nullptr;
    };

    // NVIDIA 的 EGL dmabuf 导入只能绑到 GL_TEXTURE_EXTERNAL_OES,Qt 的
    // 场景图只认 sampler2D。使用双缓冲 2D 输出纹理交替 blit(仅在新帧
    // 到达时执行),避免覆盖 plasmashell 正在采样的上一帧导致驱动同步停顿。
    bool ensureOutputTargets();
    bool blitToOutput(int slotIdx, int outIdx);

    QTimer m_timer;
    QMetaObject::Connection m_frameSwappedConn;
    QMetaObject::Connection m_sgInvalidatedConn;
    int m_fd = -1;
    uchar *m_map = nullptr;
    qsizetype m_mapLen = 0;
    QImage m_frame;
    bool m_dirty = false;
    quint64 m_lastSeq = 0;
    qint64 m_lastFrameMs = 0;
    qint64 m_lastAttachTry = 0;

    // dmabuf 零拷贝
    bool m_dmabuf = false;
    qint64 m_lastDmabufTry = 0;
    quint32 m_dmabufW = 0;
    quint32 m_dmabufH = 0;
    quint32 m_fourcc = 0;
    int m_slot = 0;
    QVector<DmabufSlot> m_slots;
    // 待在渲染线程上回收的旧 GL 纹理 / QSGTexture(重连或尺寸变更时填充)
    QVector<unsigned int> m_retiredTex;
    QVector<QSGTexture *> m_retiredQsg;

    // 双缓冲 2D 输出目标(仅 external OES 路径使用)
    unsigned int m_outTex[2] = { 0, 0 };
    unsigned int m_outFbo[2] = { 0, 0 };
    QSGTexture *m_outQsg[2] = { nullptr, nullptr };
    int m_outIdx = 0;
    bool m_outHasFrame = false;
    unsigned int m_outProg = 0;
    unsigned int m_outVbo = 0;
    int m_attrPos = -1;
    int m_attrUv = -1;
    int m_uniformTex = -1;
    QSize m_outSize;
};
