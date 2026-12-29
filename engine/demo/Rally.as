package {
    import flash.display.Sprite;
    import flash.events.Event;
    import flash.events.KeyboardEvent;

    // Rally Lights. Hit the puck through the moving gap for a two-point goal.
    public class Rally extends Sprite {
        private var held:Object = {};
        private var left:int = 90, right:int = 90;
        private var px:int = 160, py:int = 90, vx:int = 3, vy:int = 2;
        private var a:int = 0, b:int = 0, tick:int = 0, bonus:Boolean = false;

        public function Rally() {
            stage.addEventListener(KeyboardEvent.KEY_DOWN, press);
            stage.addEventListener(KeyboardEvent.KEY_UP, release);
            addEventListener(Event.ENTER_FRAME, update);
        }
        private function press(e:KeyboardEvent):void { held[e.keyCode] = true; }
        private function release(e:KeyboardEvent):void { held[e.keyCode] = false; }
        private function move(y:int, up:int, down:int):int {
            return Math.max(25, Math.min(155, y + (held[down]?5:0) - (held[up]?5:0)));
        }
        private function box(x:int,y:int,w:int,h:int,color:uint):void {
            graphics.beginFill(color);
            graphics.drawRect(x,y,w,h);
            graphics.endFill();
        }
        private function update(e:Event):void {
            ++tick;
            left = move(left,87,83);
            right = move(right,38,40);
            var gate:int = 30 + Math.abs(120 - tick % 240);
            px += vx;
            py += vy;
            if (py <= 10 || py >= 170) vy = -vy;
            if (Math.abs(px-160) < 3 && Math.abs(py-gate) < 18) bonus = true;
            if ((vx < 0 && px <= 22 && px >= 19 && Math.abs(py-left) <= 21) ||
                (vx > 0 && px >= 298 && px <= 301 && Math.abs(py-right) <= 21)) {
                vx = -vx;
                bonus = false;
            }
            if (px < 0 || px > 320) {
                if (px < 0) b += bonus ? 2 : 1;
                else a += bonus ? 2 : 1;
                if (a >= 7 || b >= 7) { a = 0; b = 0; }
                px = 160; py = 90; bonus = false; vx = -vx;
            }
            graphics.clear();
            box(0,0,320,180,0x10172E);
            box(0,5,320,2,0x39486C); box(0,173,320,2,0x39486C);
            for (var i:int=10;i<172;i+=8) box(159,i,2,4,0x39486C);
            box(157,gate-18,6,3,0xFFCA60); box(157,gate+15,6,3,0xFFCA60);
            box(14,left-18,6,36,0x55EAD1); box(300,right-18,6,36,0xFF7294);
            for (i=0;i<7;i++) {
                box(144-i*9,12,6,4,i<a?0x55EAD1:0x293857);
                box(170+i*9,12,6,4,i<b?0xFF7294:0x293857);
            }
            box(px-3,py-3,6,6,bonus?0xFFCA60:0xFFFFFF);
            trace(tick,left,right,px,py,vx,vy,a,b,bonus);
        }
    }
}
