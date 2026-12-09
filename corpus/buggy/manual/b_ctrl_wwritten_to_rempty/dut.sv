module b_ctrl_wwritten_to_rempty (
    input  logic wclk,
    input  logic rclk,
    input  logic rst_n,
    input  logic winc,
    input  logic rinc,
    output logic rempty
);
    logic w_written_q;
    always_ff @(posedge wclk or negedge rst_n) begin
        if (!rst_n)    w_written_q <= 1'b0;
        else if (winc) w_written_q <= 1'b1;
    end

    always_ff @(posedge rclk or negedge rst_n) begin
        if (!rst_n) rempty <= 1'b1;
        else        rempty <= (~w_written_q) | rinc;
    end
endmodule
