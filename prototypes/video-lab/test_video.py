"""Deterministic grader controls, no model inference."""
import unittest
from unittest.mock import patch
import time
import video as v

class Controls(unittest.TestCase):
    def setUp(self):
        self.run = "Grade001"
        self.state = dict(start=time.perf_counter(), stream=True, sent=2,
                          closed=False, codes=["ABCD","JKLM"],last=0)
        v.RUNS[self.run] = self.state

    def tearDown(self):
        v.RUNS.clear()

    @patch("video.log")
    def test_before_end(self,_):
        info=v.ack(self.run,["ABCD","JKLM"])["structuredContent"]
        self.assertTrue(info["correct"] and info["beforeFinal"])
        self.assertTrue(v.ack(self.run,["ABCD","JKLM"])["isError"])

    @patch("video.log")
    def test_late(self,_):
        self.state["closed"]=True
        info=v.ack(self.run,["ABCD","JKLM"])["structuredContent"]
        self.assertTrue(info["correct"])
        self.assertFalse(info["beforeFinal"])

    @patch("video.log")
    def test_partial(self,_):
        info=v.ack(self.run,["????","JKLM"])["structuredContent"]
        self.assertEqual(info["matched"],1)
        self.assertFalse(info["beforeFinal"])

    @patch("video.log")
    def test_unsent(self,_):
        self.state["sent"]=1
        self.assertFalse(v.ack(self.run,["ABCD","JKLM"])["structuredContent"]["beforeFinal"])

    def test_params(self):
        for layout in ("sheet","blocks"):
            for live in (True,False):
                v.validate("video_pack",dict(run=self.run,layout=layout,live=live))
        for layout,live in (("grid",False),("blocks",1),("sheet","false")):
            with self.assertRaises(ValueError):
                v.validate("video_pack",dict(run=self.run,layout=layout,live=live))
        for fps in (0,True,6,10.0,11):
            with self.assertRaises(ValueError):
                v.validate("video_stream",dict(run=self.run,fps=fps))
        for fps in (5,10):
            v.validate("video_stream",dict(run=self.run,fps=fps))
        for count in (1,11,True,"4"):
            with self.assertRaises(ValueError):
                v.validate("video_burst",dict(run=self.run,fps=5,count=count))
        for count in (2,4,10):
            v.validate("video_burst",dict(run=self.run,fps=10,count=count))

if __name__=="__main__":
    unittest.main()
