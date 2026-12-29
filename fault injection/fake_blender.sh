#!/bin/sh
# takes the arguments worker/app.py gives to blender and spends 40 ms on each frame
file=$2
output=$4
frame=${10}
end_frame=${12}

while [ "$frame" -le "$end_frame" ]; do
    sleep 0.04
    echo "$(cat "$file") $frame" > "$output$(printf '%04d' "$frame").png"
    frame=$((frame + 1))
done
