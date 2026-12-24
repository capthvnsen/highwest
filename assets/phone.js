// "Add photo" opens the picker, makes the photo small enough for a text and adds it. Without
// this script the picker and the button stand side by side and the server says when it is too big.
document.querySelectorAll("[data-photo]").forEach((box) => {
  const [file, button] = box.children;
  const small = async (photo) => {
    if (photo.type === "image/gif") return photo;
    const image = await createImageBitmap(photo);
    // Drawn again, so where it was taken stays on the phone. Carriers take about 600 KB for sure.
    for (const [side, quality] of [[1600, 0.8], [1200, 0.7], [800, 0.6]]) {
      const scale = Math.min(1, side / Math.max(image.width, image.height));
      const canvas = document.createElement("canvas");
      canvas.width = Math.max(1, Math.round(image.width * scale));
      canvas.height = Math.max(1, Math.round(image.height * scale));
      const pen = canvas.getContext("2d");
      pen.fillStyle = "#fff";
      pen.fillRect(0, 0, canvas.width, canvas.height);
      pen.drawImage(image, 0, 0, canvas.width, canvas.height);
      const made = await new Promise((done) => { canvas.toBlob(done, "image/jpeg", quality); });
      if (made && (made.size < 600_000 || side === 800)) return new File([made], "photo.jpg", { type: made.type });
    }
    return photo;
  };
  file.hidden = true;
  button.addEventListener("click", (event) => {
    if (file.files.length) return;
    event.preventDefault();
    file.click();
  });
  file.addEventListener("change", async () => {
    if (!file.files.length || button.getAttribute("aria-busy")) return;
    button.setAttribute("aria-busy", "true");
    button.textContent = "Adding photo…";
    try {
      const chosen = new DataTransfer();
      chosen.items.add(await small(file.files[0]));
      file.files = chosen.files;
    } catch {
      // Not one this browser can draw: the server says what to choose.
    }
    file.form.requestSubmit(button);
  });
});

// hw.js sends forms without their files, so the browser sends the ones with a photo itself.
document.addEventListener("submit", (event) => {
  if (event.submitter?.formEnctype === "multipart/form-data") event.target.dataset.native = "";
}, true);
