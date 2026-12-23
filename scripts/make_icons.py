from PIL import Image, ImageDraw
import os

os.chdir(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
S = 1024
SCALE = 1.24   # 中心图案整体放大系数
W_BASE = 44    # 弧线基础线宽（放大前）

img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
grad = Image.new("RGBA", (S, S))
gd = ImageDraw.Draw(grad)
c1 = (59, 130, 246)
c2 = (124, 58, 237)
for y in range(S):
    t = y / (S - 1)
    gd.line([(0, y), (S, y)], fill=(
        int(c1[0] + (c2[0] - c1[0]) * t),
        int(c1[1] + (c2[1] - c1[1]) * t),
        int(c1[2] + (c2[2] - c1[2]) * t), 255))
mask = Image.new("L", (S, S), 0)
# 256 下 50px 圆角，符合程序图标底板规范
ImageDraw.Draw(mask).rounded_rectangle([0, 0, S - 1, S - 1], radius=200, fill=255)
img.paste(grad, (0, 0), mask)

d = ImageDraw.Draw(img)
w = round(W_BASE * SCALE)  # 弧线线宽
cx = cy = S // 2
R = 270 * SCALE            # 弧线外半径
bbox = [cx - R, cy - R, cx + R, cy + R]
d.arc(bbox, start=-58, end=58, fill=(255, 255, 255, 240), width=w)
d.arc(bbox, start=122, end=238, fill=(255, 255, 255, 240), width=w)


def sc(pts):
    return [(cx + (x - cx) * SCALE, cy + (y - cy) * SCALE) for x, y in pts]


# 中心对称闪电：下半部分按画布中心 (512,512) 镜像出上半部分，上下尖头等高
pts = [(577, 247), (361, 543), (495, 543), (447, 777), (663, 481), (529, 481)]
d.polygon(sc(pts), fill=(255, 255, 255, 255))

img = img.resize((256, 256), Image.LANCZOS)
img.save("src/icon.png")
img.save("src-tauri/icons/icon.png")
for s in (32, 128, 256):
    img.resize((s, s), Image.LANCZOS).save(f"src-tauri/icons/{s}x{s}.png")
img.save("src-tauri/icons/128x128@2x.png")
img.save("src-tauri/icons/icon.ico", sizes=[
    (16, 16), (20, 20), (24, 24), (32, 32), (40, 40),
    (48, 48), (64, 64), (96, 96), (128, 128), (256, 256),
])
print("icons ok")