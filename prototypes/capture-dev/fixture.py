import base64
import ctypes
import io
import json
import os
from pathlib import Path
import secrets
import subprocess
import time
import tkinter as tk
from PIL import Image, ImageDraw, ImageFont, ImageTk
from mcp.types import CallToolResult

OUT = Path(__file__).resolve().parents[2] / "artifacts/dev-capture"
user = ctypes.windll.user32
user.SetProcessDpiAwarenessContext(-4)
user.GetAncestor.restype = ctypes.c_void_p
user.GetForegroundWindow.restype = ctypes.c_void_p


def validate_image(data, expected):
    raw = base64.b64decode(data, validate=True)
    with Image.open(io.BytesIO(raw)) as img:
        if img.format != "PNG" or img.size != expected.size or img.convert("RGB").tobytes() != expected.tobytes():
            raise ValueError("Not the synthetic image")
        # Re-encode only verified pixels, stripping all auxiliary PNG fields.
        clean = io.BytesIO()
        img.convert("RGB").save(clean, format="PNG")
        return base64.b64encode(clean.getvalue()).decode()


class Fixture:
    def __init__(self):
        self.root = tk.Tk()
        self.root.withdraw()
        self.root.overrideredirect(True)
        self.root.geometry("400x160+40+50")
        self.root.attributes("-topmost",True)
        self.label = tk.Label(self.root, bd=0, highlightthickness=0, padx=0,pady=0)
        self.label.pack()
        self.label.bind("<ButtonRelease-1>", self.click)
        self.font = ImageFont.truetype("C:/Windows/Fonts/consolab.ttf",80)
        self.armed = False
        self.worker = None
        self.hide_at = 0

    def draw(self, text):
        self.expected = Image.new("RGB",(400,160),"#152a40")
        d = ImageDraw.Draw(self.expected)
        if text=="READY":
            d.text((200,80),text,anchor="mm",fill="white",font=self.font)
        else:
            if len(text)!=6:
                raise ValueError("Expected six symbols")
            for index,symbol in enumerate(text):
                x=40+64*index
                d.rounded_rectangle((x-30,23,x+30,137),radius=6,fill="#284760")
                box=d.textbbox((x,80),symbol,anchor="mm",font=self.font)
                if not (x-30<box[0]<box[2]<x+30 and 23<box[1]<box[3]<137):
                    raise ValueError("Symbol outside cell")
                d.text((x,80),symbol,anchor="mm",fill="white",font=self.font)
        self.photo = ImageTk.PhotoImage(self.expected,master=self.root)
        self.label.configure(image=self.photo)
        self.root.update_idletasks()

    def click(self, event):
        if self.armed and abs(event.x-200)<=1 and abs(event.y-80)<=1:
            self.armed = False
            self.code = "".join(secrets.choice("ABCDEFGHJKLMNPQRSTUVWXYZ23456789") for _ in range(6))
            self.draw(self.code)
            self.painted = time.perf_counter()

    def tick(self):
        self.root.update()
        if self.hide_at and time.perf_counter() >= self.hide_at:
            self.hide()

    def hide(self):
        self.hide_at = 0
        self.armed = False
        self.root.withdraw()

    def prepare(self):
        self.code = None
        self.draw("READY")
        self.root.deiconify()
        self.root.lift()
        self.root.update()
        hwnd = user.GetAncestor(self.root.winfo_id(),2)
        self.root.focus_force()
        self.root.update()
        if not hwnd:
            self.hide()
            raise RuntimeError("Fixture needs foreground")
        if not self.worker:
            self.worker = subprocess.Popen([str(OUT/"fixture.exe"),"capture-fixture"],
                stdin=subprocess.PIPE,stdout=subprocess.PIPE, text=True,
                env=dict(os.environ,CAPTURE_FIXTURE_PID=str(os.getpid()),CAPTURE_FIXTURE_HWND=hex(hwnd)),
                creationflags=subprocess.CREATE_NO_WINDOW)
        self.armed = True
        self.hide_at = time.perf_counter()+45

    def call(self, op):
        if op != "snapshot":
            self.prepare()
        elif not self.hide_at:
            raise RuntimeError("No active fixture")
        try:
            self.worker.stdin.write(op+"\n")
            self.worker.stdin.flush()
            import win32pipe, msvcrt
            pipe = msvcrt.get_osfhandle(self.worker.stdout.fileno())
            limit = time.perf_counter()+4
            while not win32pipe.PeekNamedPipe(pipe,0)[1]:
                self.tick()
                if time.perf_counter()>limit:
                    self.worker.kill()
                    raise RuntimeError("Timeout")
                time.sleep(.002)
            data = json.loads(self.worker.stdout.readline())
            self.tick()
            if "error" in data or not self.code:
                raise RuntimeError(data.get("error","Click did not repaint"))
            result = CallToolResult.model_validate(data)
            images = [b for b in result.content if b.type=="image"]
            if len(images) != (0 if op=="off" else 1):
                raise RuntimeError("Unexpected image count")
            if images:
                images[0].data = validate_image(images[0].data,self.expected)
                self.hide()
            return result
        except Exception:
            self.hide()
            raise

    def close(self):
        if self.worker:
            self.worker.stdin.close()
            self.worker.wait(timeout=5)
        self.root.destroy()


if __name__=="__main__":
    f=Fixture()
    try:
        for symbol in "ABCDEFGHJKLMNPQRSTUVWXYZ23456789":
            f.draw(symbol*6)
            for i in range(6):
                cell=f.expected.crop((10+64*i,24,70+64*i,137))
                assert any(min(pixel)>240 for pixel in cell.get_flattened_data())
        print("PASS all 32 symbols visible in each of six cells")
        for op in ["window"]+["off","snapshot","window"]*3:
            if op=="snapshot":
                time.sleep(.045)
            start=time.perf_counter()
            r=f.call(op)
            assert f.code not in json.dumps(r.structuredContent)
            assert all(f.code not in b.text for b in r.content if b.type=="text")
            if op!="off":
                wrong=f.expected.copy()
                wrong.putpixel((0,0),(255,0,0))
                try:
                    validate_image(next(b.data for b in r.content if b.type=="image"),wrong)
                except ValueError:
                    pass
                else:
                    raise AssertionError("One altered pixel should block the image")
            print(op, "verified",round((time.perf_counter()-start)*1000,2),"ms")
    finally:
        f.close()

