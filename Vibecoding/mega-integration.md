I have a mega 3TB account (www.mega.nz)

I want to be able to see the mega files in the BeeFile tool. So I can copy over files etc.
Can you chaeck what the best options are, it needs to be fast, easy to use etc.

./target/release/mega-probe --email bart.roelant@gmail.com

./target/release/mega-probe --lib megalib --email bart.roelant@gmail.com --download "MegaTest/test.mp4"
./target/release/mega-probe --lib mega    --email bart.roelant@gmail.com --download "MegaTest/test.mp4"


These can wait for later branches:

1. Cancel a running transfer. Right now a large upload or download can't be stopped. This is the most useful one.
2. Faster uploads. Uploads go one file at a time; downloads already do four at once.
3. Copying within MEGA. It currently downloads and re-uploads. MEGA's API has a server-side copy that would be instant.
4. Same-name items. When a MEGA folder holds two items with the same name, BeeFile only reaches the first.
5. Cache cleanup. The download cache in ~/.cache/beefile/mega is never cleared automatically.
