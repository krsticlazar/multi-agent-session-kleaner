"""Draw the MASKL icon and its Windows resource."""
from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
image = Image.new("RGBA", (512, 512))
draw = ImageDraw.Draw(image)
draw.rounded_rectangle((24, 24, 488, 488), radius=104, fill="#181A20")
# A stack of session cards with a diagonal cleaning brush.
for y in (108, 183, 258):
    draw.rounded_rectangle((92, y, 360, y + 54), radius=18, fill="#8E9BFF")
draw.line((380, 116, 250, 340), fill="#EDEDF0", width=32)
draw.polygon([(228, 301), (300, 343), (272, 416), (159, 350)], fill="#EDEDF0")
draw.line((188, 368, 229, 393), fill="#181A20", width=8)
icon = image.resize((256, 256), Image.Resampling.LANCZOS)
icon.save(HERE / "icon.png")
icon.save(HERE / "icon.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])