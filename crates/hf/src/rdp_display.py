"""由目标机的临时用户服务持有 Mutter 虚拟屏，帧只送入丢弃端。"""

import os
import subprocess
import sys
import time
from pathlib import Path


CAST = "org.gnome.Mutter.ScreenCast"
DISPLAY = "org.gnome.Mutter.DisplayConfig"
IDLE_SECONDS = 600


def active_outputs(logical):
    # 只认已启用的逻辑屏，插上线但尚未点亮时保留临时屏。
    return [spec for monitor in logical for spec in monitor[5]]


def connected(port):
    # 查询服务端已建立的连接，忽略监听套接字和本地长驻转发。
    return bool(subprocess.check_output(
        ["ss", "-Htn", "state", "established", "( sport = :" + port + " )"],
        timeout=3,
    ).strip())


class Lifetime:
    """从首次就绪、最近一次打开或最后一次有连接起算，取三者中最晚的时间。"""

    def __init__(self, output, stamp, now):
        self.output = output
        self.stamp = stamp
        self.last_use = now

    def finished(self, outputs, stamp, online, now):
        if outputs != [self.output]:
            return "显示输出已变化，释放临时虚拟屏"
        if online or stamp != self.stamp:
            self.stamp = stamp
            self.last_use = now
        if now - self.last_use >= IDLE_SECONDS:
            return "远程桌面已断开十分钟，释放临时虚拟屏"
        return None


def serve(port):
    # 只在真正需要创建虚拟屏时加载桌面库。
    from gi.repository import Gio, GLib

    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    loop = GLib.MainLoop()
    marker = Path(os.environ["RUNTIME_DIRECTORY"]) / "ready"
    process = None
    lifetime = None
    started = time.monotonic()

    def call(path, interface, method, args=None, dest=CAST):
        return bus.call_sync(dest, path, interface, method, args, None, 0, 3000, None).unpack()

    def screens():
        return call("/org/gnome/Mutter/DisplayConfig", DISPLAY, "GetCurrentState", dest=DISPLAY)[1:3]

    # 启动期间可能有另一个程序或用户接入了显示器。
    if any(screens()):
        return
    session, = call("/org/gnome/Mutter/ScreenCast", CAST, "CreateSession", GLib.Variant("(a{sv})", ({},)))
    stream, = call(session, CAST + ".Session", "RecordVirtual",
                   GLib.Variant("(a{sv})", ({"is-platform": GLib.Variant("b", True)},)))

    def pipewire_ready(_bus, _sender, _path, _interface, _event, args):
        nonlocal process
        if process is not None:
            return
        # PipeWire 协商出分辨率后 Mutter 才建立显示输出。无录制、网络或文件输出。
        process = subprocess.Popen([
            "gst-launch-1.0", "-q", "pipewiresrc", "path=" + str(args.unpack()[0]), "!",
            "video/x-raw,width=2560,height=1440,max-framerate=30/1", "!",
            "fakesink", "sync=false", "enable-last-sample=false",
        ])

    def check():
        nonlocal lifetime
        now = time.monotonic()
        if process is not None and process.poll() is not None:
            raise RuntimeError("PipeWire 虚拟屏管道已结束")
        outputs = active_outputs(screens()[1])
        if lifetime is None:
            if now - started >= 10:
                raise RuntimeError("等待虚拟屏就绪超时")
            if process is None or not outputs:
                return
            if len(outputs) != 1 or outputs[0][2] != "Virtual remote monitor":
                loop.quit()
                return
            marker.touch()
            lifetime = Lifetime(outputs[0], marker.stat().st_mtime_ns, now)
            print("临时虚拟屏已就绪")
            return
        # 短暂的端口查询失败不应踢掉正在使用桌面的用户。
        try:
            online = connected(port)
        except (OSError, subprocess.SubprocessError) as error:
            print("无法查询远程连接", error, file=sys.stderr)
            online = True
        reason = lifetime.finished(outputs, marker.stat().st_mtime_ns, online, now)
        if reason:
            print(reason)
            loop.quit()

    def tick():
        try:
            check()
        except Exception as error:
            print("临时虚拟屏监测失败", error, file=sys.stderr)
            loop.quit()
        if loop.is_running():
            GLib.timeout_add(5000 if lifetime else 200, tick)
        return False

    bus.signal_subscribe(CAST, CAST + ".Stream", "PipeWireStreamAdded", stream, None, 0, pipewire_ready)
    bus.signal_subscribe(CAST, CAST + ".Session", "Closed", session, None, 0, lambda *args: loop.quit())
    try:
        call(session, CAST + ".Session", "Start")
        GLib.timeout_add(200, tick)
        loop.run()
    finally:
        marker.unlink(missing_ok=True)
        if process is not None and process.poll() is None:
            process.terminate()
            process.wait(timeout=3)
        try:
            call(session, CAST + ".Session", "Stop")
        except GLib.Error:
            pass  # 会话已经被桌面关闭。


if __name__ == "__main__":
    serve(sys.argv[1])
