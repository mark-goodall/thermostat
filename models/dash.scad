height=62.83;
width=95.0;
riser_offset=5.0;
riser_height=4.75;
riser_radius = 5.8/2;
riser_bite=1.5;
sd_slot_start = 32;
sd_slot_end = 47;
sd_slot_height = 3.2;
horizontal_edge=2;
vertical_edge=4;
clearance = 20;

depth=52;
angle_deg=10;

$fn=24;



difference() {
    cube([width, height, depth]);

    // Cut out a wedge to angle upwards
    translate([0, -height+6, 0]) {
        rotate([angle_deg, 0, 0]) {
          translate([-width,0, -depth]) {
          cube([width*3, height, 3*depth]);
          }
        }
    }
    
    // Hole for usb
    translate([80, 20, 0]) {
        cylinder(r=10, h=20);
    }
    
    // Cut for the main body of the display
    translate([vertical_edge, horizontal_edge, depth-clearance]) {
        cube([width - vertical_edge*2, height-horizontal_edge*2, clearance+0.01]); 
    }
    
    // Cut out for sd card slot
    translate([sd_slot_start, -0.01, depth-sd_slot_height]) {
        cube([sd_slot_end - sd_slot_start, 10, sd_slot_height+0.01]);
    }
    
    translate([vertical_edge, horizontal_edge+8, 3]) {
    cube([width - vertical_edge*2, height-horizontal_edge*2-10, clearance+0.01 + 10]);
}
    
    translate([riser_offset, riser_offset, 0]) {
        // Cut for the screw holes (all the way through)
        cylinder(r = 1, h=depth+0.01);
        // Space for the riser
        translate([0,0,depth-riser_height]) {
            cylinder(r = riser_radius, h=riser_height+0.01);
        }
        // Space for the screw
        cylinder(r = riser_radius, h = depth - riser_height - riser_bite);
    }
    translate([width - riser_offset, height - riser_offset, 0]) {
        cylinder(r = 1, h=depth+0.01);
        translate([0,0,depth-riser_height]) {
            cylinder(r = riser_radius, h=riser_height+0.01);
        }
        cylinder(r = riser_radius, h = depth - riser_height - riser_bite);
    }
    translate([riser_offset, height - riser_offset, 0]) {
        cylinder(r = 1, h=depth+0.01);
        translate([0,0,depth-riser_height]) {
            cylinder(r = riser_radius, h=riser_height+0.01);
        }
        cylinder(r = riser_radius, h = depth - riser_height - riser_bite);
    }
    translate([width - riser_offset, riser_offset, 0]) {
        cylinder(r = 1, h=depth+0.01);
        translate([0,0,depth-riser_height]) {
            cylinder(r = riser_radius, h=riser_height+0.01);
        }
        cylinder(r = riser_radius, h = depth - riser_height - riser_bite);
    }
}