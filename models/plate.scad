include <SBC_Model_Framework/sbc_models.scad>

$fn=32;

//sbc("rpi4b");



riser_height=3;
riser_radius=3;
pcb_width=48.37;
pcb_length=74.46;
pcb_height=1;
pcb_risen=6;
heat_insert_radius = 3.2/2;

translate([5.5, 5, 0]) {
    difference() {
        union() {
            
            translate([-5.5, -5, 0]) {
                difference() {
                    cube([82, 55, 3]);

                    translate([3.5, 3.5, -0.5]) {
                        cylinder(h=10, r=1);
                        translate([0, 0, 1.5]) {
                            cylinder(h=10, r=2.2);
                        }
                        translate([58, 49, 0]) {
                            cylinder(h=10, r=1);
                           translate([0, 0, 1.5]) {
                                cylinder(h=10, r=2.2);
                            }
                        }
                    }
                }
            }
            
            /*
            translate([0,0,pcb_risen]) {
                difference() {
                    color("blue") cube([pcb_length, pcb_width, pcb_height]);
                    translate([2.5, 2.5, -0.5]) {
                        cylinder(h=10, r=1.5);
                    }
                    
                    translate([2.5, pcb_width-2.5, -0.5]) {
                        cylinder(h=10, r=1.5);
                    }
                    
                    translate([pcb_length - 2.5, 2.5, -0.5]) {
                        cylinder(h=10, r=1.5);
                    }
                }
            }
            */
            
            translate([2.5, 2.5, 0]) {
                cylinder(h=pcb_risen, r=4.2);
            }
            
            translate([2.5, pcb_width-2.5, 0]) {
                cylinder(h=pcb_risen, r=4.2);
            }
            
            translate([pcb_length - 2.5, 2.5, 0]) {
                cylinder(h=pcb_risen, r=4.2);
            }
        }
        
        translate([2.5, 2.5, 1.5]) {
            cylinder(h=pcb_risen, r=heat_insert_radius);
        }
        
        translate([2.5, pcb_width-2.5, 1.5]) {
            cylinder(h=pcb_risen, r=heat_insert_radius);
        }
        
        translate([pcb_length - 2.5, 2.5, 1.5]) {
            cylinder(h=pcb_risen, r=heat_insert_radius);
        }
        
    }
}