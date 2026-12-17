"""Gera logo.png — marca minimalista 'Comando Filmes' com tema de cinema.

Desenho: retângulo escuro arredondado, moldura de filme (perfurações
superiores/inferiores) com triângulo play em vermelho accent, wordmark
'COMANDO' + 'FILMES' espaçado em cinza abaixo.
"""
from PIL import Image, ImageDraw, ImageFont

W, H = 1200, 480
ACCENT = (229, 9, 20)
BG_TOP = (22, 22, 32)
BG_BOT = (12, 12, 18)
TXT = (235, 235, 240)
TXT_DIM = (140, 140, 155)


def font(size, bold=True):
    # tenta fontes do Windows; cai pra default
    for name in (
        "segoeuib.ttf" if bold else "segoeui.ttf",
        "arialbd.ttf" if bold else "arial.ttf",
        "DejaVuSans-Bold.ttf" if bold else "DejaVuSans.ttf",
    ):
        try:
            return ImageFont.truetype(name, size)
        except OSError:
            continue
    return ImageFont.load_default()


def main():
    img = Image.new("RGBA", (W, H), (0, 0, 0, 0))

    # fundo: gradiente vertical sutil
    bg = Image.new("RGBA", (W, H))
    px = bg.load()
    for y in range(H):
        t = y / H
        r = int(BG_TOP[0] + (BG_BOT[0] - BG_TOP[0]) * t)
        g = int(BG_TOP[1] + (BG_BOT[1] - BG_TOP[1]) * t)
        b = int(BG_TOP[2] + (BG_BOT[2] - BG_TOP[2]) * t)
        for x in range(W):
            px[x, y] = (r, g, b, 255)
    mask = Image.new("L", (W, H), 0)
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, W - 1, H - 1], radius=36, fill=255)
    img.paste(bg, (0, 0), mask)

    d = ImageDraw.Draw(img)

    # --- ícone: moldura de filme com play ---
    ix, iy, iw, ih = 150, 110, 260, 200  # área do ícone
    # corpo da moldura
    d.rounded_rectangle([ix, iy, ix + iw, iy + ih], radius=18,
                        fill=(16, 16, 24, 255), outline=(60, 60, 78, 255), width=3)
    # perfurações do filme (faixas superior/inferior)
    hole_w, hole_h, gap = 26, 14, 18
    y_top = iy + 16
    y_bot = iy + ih - 16 - hole_h
    x = ix + 18
    while x + hole_w <= ix + iw - 18:
        d.rounded_rectangle([x, y_top, x + hole_w, y_top + hole_h], radius=4,
                            fill=(52, 52, 70, 255))
        d.rounded_rectangle([x, y_bot, x + hole_w, y_bot + hole_h], radius=4,
                            fill=(52, 52, 70, 255))
        x += hole_w + gap
    # triângulo play (accent) centralizado
    cx, cy = ix + iw // 2, iy + ih // 2
    s = 46
    d.polygon([(cx - s * 0.55, cy - s), (cx - s * 0.55, cy + s),
               (cx + s, cy)], fill=ACCENT)

    # --- wordmark ---
    tx = ix + iw + 60
    ty = iy + 30
    f1 = font(96)
    f2 = font(44, bold=False)
    d.text((tx, ty), "COMANDO", font=f1, fill=TXT)
    # 'FILMES' espaçado
    word = "FILMES"
    spacing = 22
    widths = [d.textlength(ch, font=f2) for ch in word]
    total = sum(widths) + spacing * (len(word) - 1)
    x = tx
    for ch, w in zip(word, widths):
        d.text((x, ty + 108), ch, font=f2, fill=ACCENT)
        x += w + spacing
    # tagline sutil
    d.text((tx, ty + 175), "filmes e séries", font=font(30, bold=False),
           fill=TXT_DIM)

    img.save("logo.png")
    print("logo.png gerada:", img.size)


if __name__ == "__main__":
    main()
