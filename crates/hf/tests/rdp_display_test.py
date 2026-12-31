"""虚拟屏回收测试。使用模拟时钟，不连接真实桌面或用户总线。"""

import runpy
import unittest
from pathlib import Path


worker = runpy.run_path(str(Path(__file__).resolve().parents[1] / "src" / "rdp_display.py"))


class DisplayTest(unittest.TestCase):
    def setUp(self):
        self.screen = ["Meta-0", "MetaVendor", "Virtual remote monitor", "1"]
        self.screens = [self.screen]
        self.life = worker["Lifetime"](self.screen, 1, 0)

    def test_disconnect(self):
        # 长连接超过十分钟不退出，断开后重新计算空闲。
        self.assertIsNone(self.life.finished(self.screens, 1, True, 1800))
        self.assertIsNone(self.life.finished(self.screens, 1, False, 2399))
        self.assertIn("断开", self.life.finished(self.screens, 1, False, 2400))

    def test_reopen(self):
        # 即使重连发生在回收前的最后一个轮询周期，也要给客户端留出完整时间。
        self.assertIsNone(self.life.finished(self.screens, 2, False, 601))
        self.assertIsNone(self.life.finished(self.screens, 2, False, 1200))
        self.assertIn("断开", self.life.finished(self.screens, 2, False, 1201))

    def test_monitor_change(self):
        # 接屏后独占、镜像和扩展的逻辑屏布局均可触发回收。
        physical = ["DP-1", "屏幕", "显示器", "2"]
        for outputs in [[physical], [self.screen, physical], []]:
            logical = [[0, 0, 1.0, 0, True, outputs, {}]]
            current = worker["active_outputs"](logical)
            self.assertIn("变化", self.life.finished(current, 1, True, 1))


if __name__ == "__main__":
    unittest.main()
